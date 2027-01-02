//! Finish cover productions in their own event range. Physical Start/Finish
//! pairs stay balanced before the sink follows Pratt forward-parent links.
use crate::abi::{EventTag, FlatEvent, HostRuntime};
use lignin_base::cover::*;

fn retag(event: &mut FlatEvent, kind: u32) {
    event.tag_and_kind =
        (event.tag_and_kind & !FlatEvent::KIND_MASK) | (kind & FlatEvent::KIND_MASK);
}

pub(crate) fn end(events: &[FlatEvent], start: usize) -> usize {
    let mut depth = 0usize;
    for (i, e) in events.iter().enumerate().skip(start) {
        match e.tag() {
            EventTag::Start => depth += 1,
            EventTag::Finish => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    events.len()
}

/// Yield only immediate syntax children, skipping the contents of nested subtrees.
pub(crate) fn children(events: &[FlatEvent]) -> impl Iterator<Item = usize> + '_ {
    let mut next = 1;
    std::iter::from_fn(move || {
        while let Some(e) = events.get(next) {
            let i = next;
            next += 1;
            match e.tag() {
                EventTag::Start => {
                    next = end(events, i);
                    return Some(i);
                }
                EventTag::Finish => {
                    next = events.len();
                    return None;
                }
                EventTag::Token
                | EventTag::VirtualBeforeTrivia
                | EventTag::VirtualAtToken
                | EventTag::Empty
                | EventTag::Missing => return Some(i),
                _ => {}
            }
        }
        None
    })
}

fn mark_error(events: &mut [FlatEvent], at: usize, code: u32) {
    let Some(t) = events[at..]
        .iter()
        .find(|e| e.tag() == EventTag::Token)
        .copied()
    else {
        return;
    };
    events[0].extra |= code;
    events[0].payload_b = t.payload_a;
}

fn group_list(
    events: &mut [FlatEvent],
    slot: usize,
    item: u32,
    ident: u32,
    ty: u32,
    named: u32,
    unnamed: u32,
) {
    let Some(list) = children(events)
        .nth(slot)
        .filter(|&i| events[i].is_list() && events[i].tag() == EventTag::Start)
    else {
        return;
    };
    let mut pending = Vec::new();
    let mut invalid = None;
    let mut has_names = false;
    let mut i = list + 1;
    let list_end = end(events, list);
    while i < list_end {
        if events[i].tag() != EventTag::Start {
            i += 1;
            continue;
        }
        let j = end(events, i);
        if events[i].kind() == item {
            let mut parts = children(&events[i..j])
                .map(|k| k + i)
                .filter(|&k| events[k].tag() == EventTag::Start);
            let name = parts.next();
            let explicit =
                name.is_some_and(|k| events[k].kind() == ident) || parts.next().is_some();
            drop(parts);
            if let Some(k) = name
                && events[k].kind() == ty
            {
                let mut components =
                    children(&events[k..j]).filter(|&n| events[n + k].tag() != EventTag::Empty);
                if components.next().is_some() && components.next().is_none() {
                    pending.push(k);
                } else {
                    invalid.get_or_insert(k);
                }
            } else if !explicit {
                invalid.get_or_insert(i);
            }
            if explicit {
                has_names = true;
                for k in pending.drain(..) {
                    let close = end(events, k);
                    retag(&mut events[k], ident);
                    for e in &mut events[k + 1..close] {
                        if e.tag() == EventTag::Empty {
                            *e = FlatEvent::new(EventTag::Tombstone, 0, 0, 0, 0);
                        }
                    }
                }
            }
        }
        i = j;
    }
    retag(&mut events[0], if has_names { named } else { unnamed });
    if has_names && let Some(&k) = pending.first().or(invalid.as_ref()) {
        mark_error(events, k, FlatEvent::EXTRA_BAD_GROUP);
    }
}

/// Validate target positions, keeping operands of selectors, indices and
/// dereferences opaque. The close table makes grouping linear even for deep tuples.
struct Targets<'a> {
    allowed: &'a [u32],
    nested: &'a [u32],
}

impl Targets<'_> {
    fn invalid(&self, events: &[FlatEvent], list: bool) -> Option<usize> {
        let mut close = vec![events.len(); events.len()];
        let mut open = Vec::new();
        for (i, e) in events.iter().enumerate() {
            match e.tag() {
                EventTag::Start => open.push(i),
                EventTag::Finish => {
                    if let Some(start) = open.pop() {
                        close[start] = i + 1;
                    }
                }
                _ => {}
            }
        }
        let mut i = usize::from(list);
        while i < events.len() {
            let ev = events[i];
            if ev.tag() != EventTag::Start {
                i += 1;
                continue;
            }
            if ev.payload_a != 0 {
                i = close[i];
                continue;
            }
            if ev.is_list() || self.nested.contains(&ev.kind()) {
                i += 1;
                continue;
            }
            if self.allowed.contains(&ev.kind()) {
                i = close[i];
                continue;
            }
            // A Pratt atom may have one transparent enclosing expression.
            if let Some(atom) = events.get(i + 1)
                && atom.tag() == EventTag::Start
                && close[i + 1] + 1 == close[i]
                && self.allowed.contains(&atom.kind())
            {
                i += 1;
            } else {
                return Some(i);
            }
        }
        None
    }
}

fn assignment(
    events: &mut [FlatEvent],
    stmt: u32,
    expr: u32,
    list: u32,
    targets: Targets<'_>,
    ops: &[u32],
) {
    let Some(lhs) =
        children(events).find(|&i| events[i].tag() == EventTag::Start && events[i].kind() == list)
    else {
        return;
    };
    let stop = end(events, lhs);
    let Some(operator) = events[stop..]
        .iter()
        .position(|e| e.tag() == EventTag::Token)
        .map(|idx| stop + idx)
        .filter(|&idx| ops.contains(&events[idx].kind()))
    else {
        retag(&mut events[0], expr);
        return;
    };
    retag(&mut events[0], stmt);
    if let Some(i) = targets.invalid(&events[lhs..stop], true) {
        mark_error(events, lhs + i, FlatEvent::EXTRA_BAD_LHS);
        return;
    }
    // Only the last right-hand side in a chain supplies a value.
    let mut previous = None;
    let mut i = operator + 1;
    while i < events.len() {
        if events[i].tag() != EventTag::Start || events[i].is_list() {
            i += 1;
            continue;
        }
        let j = end(events, i);
        if events[i].kind() == list
            && let Some((a, b)) = previous.replace((i, j))
            && let Some(bad) = targets.invalid(&events[a..b], true)
        {
            mark_error(events, a + bad, FlatEvent::EXTRA_BAD_LHS);
            return;
        }
        i = j;
    }
}

/// Header slots are init, separator, condition and optionally separator, post.
/// Only the first expression moves. Its internal forward-parent offsets stay relative.
fn separated_fields(
    events: &mut [FlatEvent],
    start: usize,
    separator: u32,
    required: bool,
    post: bool,
    exceptions: &[u32],
) {
    let count = if post { 5 } else { 3 };
    let slots = children(events).skip(start).take(count).collect::<Vec<_>>();
    if slots.len() != count {
        return;
    }
    let (init, sep, cond) = (slots[0], slots[1], slots[2]);
    let separated = events[sep].kind() == separator;
    let has_init = events[init].tag() == EventTag::Start;
    let has_condition = events[cond].tag() == EventTag::Start;
    if post
        && (separated != (events[slots[3]].kind() == separator)
            || (!separated && events[slots[4]].tag() == EventTag::Start))
    {
        mark_error(events, init, FlatEvent::EXTRA_BAD_HEADER);
        return;
    }
    if !separated && has_condition {
        mark_error(events, cond, FlatEvent::EXTRA_BAD_HEADER);
        return;
    }
    let test = if separated { cond } else { init };
    if events[test].tag() == EventTag::Start {
        let term = &events[test..end(events, test)];
        let statement = children(term).any(|i| term[i].tag() == EventTag::Token);
        if statement
            && !term
                .iter()
                .any(|e| e.tag() == EventTag::Token && exceptions.contains(&e.kind()))
        {
            mark_error(events, test, FlatEvent::EXTRA_BAD_HEADER);
        }
    } else if required {
        events[cond] = FlatEvent::new(EventTag::Missing, 0, 0, 0, 0);
        mark_error(events, cond, FlatEvent::EXTRA_BAD_HEADER);
    }
    if !separated
        && has_init
        && events[sep].tag() == EventTag::Empty
        && events[cond].tag() == EventTag::Empty
    {
        events[init..=cond].rotate_right(2);
    }
}

/// A name can be a single token or a qualified name node. Compare each
/// token separately so trivia between components has no effect.
fn field_name<'a>(events: &'a [FlatEvent], path: &[u32]) -> Option<(usize, &'a [FlatEvent])> {
    let mut at = 0;
    for &slot in path {
        if events.get(at)?.tag() != EventTag::Start {
            return None;
        }
        at += children(&events[at..]).nth(slot as usize)?;
    }
    let stop = match events.get(at)?.tag() {
        EventTag::Token => at + 1,
        EventTag::Start => end(events, at),
        _ => return None,
    };
    Some((at, &events[at..stop]))
}

fn names_match(a: &[FlatEvent], b: &[FlatEvent], source: &[u8], fold: bool) -> bool {
    let token = |event: &&FlatEvent| event.tag() == EventTag::Token;
    let text = |e: &FlatEvent| {
        let start = e.payload_a as usize;
        source.get(start..start.saturating_add(e.payload_b as usize))
    };
    let mut right = b.iter().filter(token);
    for left in a.iter().filter(token) {
        let Some(other) = right.next() else {
            return false;
        };
        let (Some(x), Some(y)) = (text(left), text(other)) else {
            return false;
        };
        if !(if fold {
            x.eq_ignore_ascii_case(y)
        } else {
            x == y
        }) {
            return false;
        }
    }
    right.next().is_none()
}

impl HostRuntime {
    pub fn reshape_from_tables(
        &mut self,
        start: usize,
        op: u16,
        tables: &[Vec<u32>],
        source: &[u8],
    ) {
        if op & TABLE == 0 {
            self.reshape_events(start, op);
        } else if let Some(t) = tables.get((op & !TABLE) as usize) {
            self.apply_cover(start, t, source);
        }
    }

    pub fn apply_cover(&mut self, start: usize, table: &[u32], source: &[u8]) {
        if self
            .events
            .get(start)
            .is_none_or(|e| e.tag() != EventTag::Start)
        {
            return;
        }
        let (before, events) = self.events.split_at_mut(start);
        match *table {
            [RETAG, kind, ref allowed @ ..] => {
                retag(&mut events[0], kind);
                if !allowed.is_empty()
                    && let Some(at) = (Targets {
                        allowed,
                        nested: &[],
                    })
                    .invalid(events, true)
                {
                    mark_error(events, at, FlatEvent::EXTRA_BAD_BINDING);
                }
            }
            [MATCHING, fold, n, ref rest @ ..] if (n as usize) < rest.len() => {
                let (left, tail) = rest.split_at(n as usize);
                let right = &tail[1..];
                if right.len() == tail[0] as usize
                    && let Some((_, a)) = field_name(events, left)
                    && let Some((at, b)) = field_name(events, right)
                    && !names_match(a, b, source, fold != 0)
                {
                    mark_error(events, at, FlatEvent::EXTRA_MISMATCH);
                }
            }
            [
                SEPARATED_FIELDS,
                slot,
                sep,
                required,
                post,
                ref exceptions @ ..,
            ] => separated_fields(
                events,
                slot as usize,
                sep,
                required != 0,
                post != 0,
                exceptions,
            ),
            [GROUP_LIST, slot, item, ident, ty, named, unnamed] => {
                group_list(events, slot as usize, item, ident, ty, named, unnamed)
            }
            [RETAG_PARENT_ON_SEPARATOR, wrapper, sep, target] => {
                if let Some(parent) = before.last_mut()
                    && parent.tag() == EventTag::Start
                    && parent.kind() == wrapper
                    && children(events).any(|i| {
                        events[i].tag() == EventTag::Start
                            && events[i].is_list()
                            && children(&events[i..]).any(|j| {
                                events[i + j].tag() == EventTag::Token
                                    && events[i + j].kind() == sep
                            })
                    })
                {
                    retag(parent, target);
                }
            }
            [ASSIGNMENT, stmt, expr, list, n, m, ref rest @ ..]
                if n.saturating_add(m) as usize <= rest.len() =>
            {
                let (allowed, rest) = rest.split_at(n as usize);
                let (nested, ops) = rest.split_at(m as usize);
                assignment(events, stmt, expr, list, Targets { allowed, nested }, ops);
            }
            [LHS, slot, n, ref rest @ ..] if n as usize <= rest.len() => {
                let (allowed, nested) = rest.split_at(n as usize);
                let targets = Targets { allowed, nested };
                let child = children(events)
                    .filter(|&i| events[i].tag() != EventTag::Start || events[i].payload_a == 0)
                    .nth(slot as usize);
                if let Some(i) = child
                    && events[i].tag() == EventTag::Start
                    && let Some(bad) = targets.invalid(&events[i..end(events, i)], false)
                {
                    mark_error(events, i + bad, FlatEvent::EXTRA_BAD_LHS);
                }
            }
            _ => {}
        }
    }
}
