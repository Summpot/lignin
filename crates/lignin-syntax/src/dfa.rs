//! Longest-prefix matching for the generated Rust lexer and the JIT and Wasm hosts.
//! Acceleration is derived from the final DFA, after token priorities and modes
//! have been resolved. It never uses the spelling of a regular expression.

use crate::simd;

const STEP: u16 = 0;
const STOP: u16 = u16::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scan {
    /// Every possible input scalar returns to this state.
    Rest,
    Until(u8),
    Until2(u8, u8),
    Until3(u8, u8, u8),
    /// One byte per low nibble, one bit per high nibble. If all Unicode
    /// scalars loop, encode stop bytes instead, so UTF-8 bytes need no test.
    Class([u8; 16], bool),
}

pub struct Plan {
    /// (accepted kind, action) pairs keep the common path to a single load.
    /// Actions other than STEP and STOP are one-based indices into scans.
    pub states: Vec<(u16, u16)>,
    pub scans: Vec<Scan>,
}

impl Plan {
    pub fn new<I: Iterator<Item = (Option<char>, u16)>>(
        rows: &[[u16; 128]],
        accept: &[u16],
        unicode_edges: impl Fn(usize) -> I,
    ) -> Self {
        let mut states = Vec::with_capacity(rows.len());
        let mut scans = Vec::new();
        for (id, row) in rows.iter().enumerate() {
            let action = if row.iter().all(|&edge| edge == u16::MAX)
                && unicode_edges(id).all(|(_, edge)| edge == u16::MAX)
            {
                STOP
            } else if row.contains(&(id as u16)) && scans.len() < (STOP - 1) as usize {
                scans.push(Scan::from_row(id as u16, row, unicode_edges(id)));
                scans.len() as u16
            } else {
                STEP
            };
            states.push((accept[id], action));
        }
        Self { states, scans }
    }
}

impl Scan {
    fn from_row(
        id: u16,
        row: &[u16; 128],
        mut edges: impl Iterator<Item = (Option<char>, u16)>,
    ) -> Self {
        // Exact Unicode exceptions can share a stop byte, e.g. U+2028
        // and U+2029 in JavaScript comments. Stop on the UTF-8 lead byte
        // and let the DFA distinguish the complete scalar.
        let mut stops = [0; 3];
        let mut count = 0;
        let mut add_stop = |byte| {
            if stops[..count].contains(&byte) {
                return true;
            }
            if count == stops.len() {
                return false;
            }
            stops[count] = byte;
            count += 1;
            true
        };
        let mut unicode = true;
        let few_stops = edges.all(|(ch, target)| {
            if target == id {
                return true;
            }
            unicode = false;
            ch.is_some_and(|c| add_stop(c.encode_utf8(&mut [0; 4]).as_bytes()[0]))
        }) && row
            .iter()
            .enumerate()
            .all(|(b, &edge)| edge == id || add_stop(b as u8));
        if few_stops {
            let [a, b, c] = stops;
            return match count {
                0 => Self::Rest,
                1 => Self::Until(a),
                2 => Self::Until2(a, b),
                _ => Self::Until3(a, b, c),
            };
        }
        let mut bits = [0; 16];
        for (b, &edge) in row.iter().enumerate() {
            if (edge == id) != unicode {
                bits[b & 15] |= 1 << (b >> 4);
            }
        }
        Self::Class(bits, unicode)
    }

    #[inline(always)]
    fn skip(&self, bytes: &[u8], pos: usize) -> usize {
        match *self {
            Self::Rest => bytes.len(),
            Self::Until(a) => simd::scan_until_byte(bytes, pos, a),
            Self::Until2(a, b) => simd::scan_until_any2(bytes, pos, a, b),
            Self::Until3(a, b, c) => simd::scan_until_any3(bytes, pos, a, b, c),
            Self::Class(ref bits, unicode) => simd::scan_class(bytes, pos, bits, unicode),
        }
    }
}

/// Returns (last accepted token, end of token, furthest transition). The
/// third offset matters for incremental parsing when a longer match fails.
/// A dead edge is the maximum value of the table's u8 or u16 element type,
/// always outside the range of state IDs.
#[inline(always)]
pub fn scan<T: Copy + Into<usize>>(
    source: &str,
    pos: usize,
    ascii: &[[T; 128]],
    states: &[(u16, u16)],
    scans: &[Scan],
    unicode: impl Fn(usize, char) -> T,
) -> (u16, usize, usize) {
    let bytes = source.as_bytes();
    let mut state = 0;
    let mut i = pos;
    let mut last = (0, pos);
    // Most punctuation, spaces and many names are one byte long. Probe
    // the next transition before touching any scan metadata. If both
    // bytes match, remember the first acceptance until the second wins.
    if let Some(&[first, second, ..]) = bytes.get(pos..)
        && (first | second).is_ascii()
    {
        let a = ascii[0][first as usize].into();
        if a >= states.len() {
            return (0, pos, pos);
        }
        let b = ascii[a][second as usize].into();
        if b >= states.len() {
            let acc = states[a].0;
            return if acc != u16::MAX {
                (acc, pos + 1, pos + 1)
            } else {
                (0, pos, pos + 1)
            };
        }
        i += 2;
        state = b;
        if states[b].0 != u16::MAX {
            last = (states[b].0, i);
        } else if states[a].0 != u16::MAX {
            last = (states[a].0, i - 1);
        }
    }
    while i < bytes.len() {
        let b = bytes[i];
        let (next, step) = if b.is_ascii() {
            (ascii[state][b as usize], 1)
        } else {
            let ch = source[i..].chars().next().unwrap();
            (unicode(state, ch), ch.len_utf8())
        };
        let prev = state;
        state = next.into();
        let Some(&(accept, action)) = states.get(state) else {
            break;
        };
        i += step;
        if action == STOP {
            return if accept != u16::MAX {
                (accept, i, i)
            } else {
                (last.0, last.1, i)
            };
        }
        if action != STEP && (prev == state || accept == u16::MAX) {
            // Self-loops are also safe in nonaccepting states such as
            // string bodies. The old acceptance must survive those scans.
            let run = &scans[action as usize - 1];
            loop {
                i = run.skip(bytes, i);
                // Fold a two-byte detour (e.g. an escape) back into this run
                // only when it passes through a nonaccepting state.
                if accept != u16::MAX {
                    break;
                }
                let Some(&[a, b, ..]) = bytes.get(i..) else {
                    break;
                };
                if !(a | b).is_ascii() {
                    break;
                }
                let mid = ascii[state][a as usize].into();
                if mid >= states.len()
                    || states[mid].0 != u16::MAX
                    || ascii[mid][b as usize].into() != state
                {
                    break;
                }
                i += 2;
            }
        }
        if accept != u16::MAX {
            last = (accept, i);
        }
    }
    (last.0, last.1, i)
}
