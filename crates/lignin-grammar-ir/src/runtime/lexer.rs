//! Host-side lexer shared by native JIT and WebAssembly parsers.
use crate::{CompiledDelimited, CompiledDfa};
use lignin_std::driver::{collect_raw_tokens, scan_raw_tokens};
use lignin_syntax::{
    dfa::{self, Plan},
    simd,
};

/// Prepare acceleration once per loaded grammar. Skip instructions are
/// derived from the validated tables, never trusted from a language pack.
pub struct Lexer {
    modes: Vec<(CompiledDfa, Plan)>,
    delimited: Vec<(u16, CompiledDelimited)>,
    delimiter_starts: [bool; 256],
}

impl Lexer {
    pub fn new(modes: Vec<CompiledDfa>, delimited: Vec<(u16, CompiledDelimited)>) -> Self {
        let modes = modes
            .into_iter()
            .map(|dfa| {
                let plan = Plan::new(&dfa.states, &dfa.accept, |s| dfa.unicode_edges(s));
                (dfa, plan)
            })
            .collect();
        // Most tokens cannot begin a delimiter. Avoid comparing each
        // variable-length prefix at every token boundary.
        let mut delimiter_starts = [false; 256];
        for (_, d) in &delimited {
            if let Some(&first) = d.open_prefix.as_bytes().first() {
                delimiter_starts[first as usize] = true;
            } else {
                delimiter_starts.fill(true);
                break;
            }
        }
        Self {
            modes,
            delimited,
            delimiter_starts,
        }
    }

    pub fn raw_tokens(&self, source: &str) -> Vec<lignin_std::RawToken> {
        let tokens = scan_raw_tokens(source, |pos| self.scan(source, pos, 0));
        collect_raw_tokens(source.len(), tokens)
    }

    #[inline]
    pub fn scan(&self, source: &str, pos: usize, mode: u16) -> (u16, usize) {
        let bytes = source.as_bytes();
        if pos < bytes.len() && self.delimiter_starts[bytes[pos] as usize] {
            for (kind, d) in &self.delimited {
                if let Some(end) = try_delimited(bytes, pos, d) {
                    return (*kind, end);
                }
            }
        }
        // Match the generated Rust dispatch. Parser modes without a
        // dedicated lexer use the initial table, including single-DFA LIR.
        if let Some((dfa, plan)) = self.modes.get(mode as usize).or(self.modes.first())
            && !dfa.states.is_empty()
        {
            let (kind, end, _) = dfa::scan(
                source,
                pos,
                &dfa.states,
                &plan.states,
                &plan.scans,
                |state, ch| dfa.next_unicode(state, ch),
            );
            if kind != 0 {
                return (kind, end);
            }
        }
        // An unknown token consumes exactly one scalar.
        (
            0x0FFD,
            pos + source[pos..].chars().next().map_or(0, char::len_utf8),
        )
    }
}

fn try_delimited(bytes: &[u8], pos: usize, d: &CompiledDelimited) -> Option<usize> {
    let open = d.open_prefix.as_bytes();
    if !bytes[pos..].starts_with(open) {
        return None;
    }
    let close = d.close_quote.as_bytes();
    let i = pos + open.len();
    if d.count_char == 0 {
        return simd::scan_delimited(bytes, i, open, close, d.nested);
    }
    let quote = close.first().copied().unwrap_or(b'"');
    simd::scan_counted(bytes, i, d.count_char, d.min_count, quote).0
}
