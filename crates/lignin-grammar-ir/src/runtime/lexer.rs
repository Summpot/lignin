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
    modes: Vec<Mode>,
}

struct Mode {
    dfa: CompiledDfa,
    plan: Plan,
    delimited: Vec<(u16, CompiledDelimited)>,
    starts: [bool; 256],
}

impl Lexer {
    pub fn new(modes: Vec<CompiledDfa>, delimited: Vec<Vec<(u16, CompiledDelimited)>>) -> Self {
        assert_eq!(modes.len(), delimited.len());
        let modes = modes
            .into_iter()
            .zip(delimited)
            .map(|(dfa, delimited)| {
                let plan = Plan::new(&dfa.states, &dfa.accept, |s| dfa.unicode_edges(s));
                let mut starts = [false; 256];
                for (_, d) in &delimited {
                    if let Some(&first) = d.open_prefix.as_bytes().first() {
                        starts[first as usize] = true;
                    } else {
                        starts.fill(true);
                        break;
                    }
                }
                Mode {
                    dfa,
                    plan,
                    delimited,
                    starts,
                }
            })
            .collect();
        Self { modes }
    }

    pub fn raw_tokens(&self, source: &str) -> Vec<lignin_std::RawToken> {
        let tokens = scan_raw_tokens(source, |pos| self.scan(source, pos, 0));
        collect_raw_tokens(source.len(), tokens)
    }

    #[inline]
    pub fn scan(&self, source: &str, pos: usize, mode: u16) -> (u16, usize) {
        self.scan_with_read(source, pos, mode, &mut 0)
    }

    pub fn scan_with_read(
        &self,
        source: &str,
        pos: usize,
        mode: u16,
        read: &mut usize,
    ) -> (u16, usize) {
        let bytes = source.as_bytes();
        if let Some(Mode {
            dfa,
            plan,
            delimited,
            starts,
        }) = self.modes.get(mode as usize).or(self.modes.first())
        {
            if pos < bytes.len() && starts[bytes[pos] as usize] {
                for (kind, d) in delimited {
                    let scanner = simd::Delimiter {
                        open: d.open_prefix.as_bytes(),
                        close: d.close_quote.as_bytes(),
                        count: d.count_char,
                        minimum: d.min_count,
                        nested: d.nested,
                    };
                    if let Some(end) = scanner.scan(bytes, pos, read) {
                        return (*kind, end);
                    }
                }
            }
            if !dfa.states.is_empty() {
                let (kind, end, through) = dfa::scan(
                    source,
                    pos,
                    &dfa.states,
                    &plan.states,
                    &plan.scans,
                    |state, ch| dfa.next_unicode(state, ch),
                );
                *read = (*read).max(through);
                if kind != 0 {
                    return (kind, end);
                }
            }
        }
        // An unknown token consumes exactly one scalar.
        (
            0x0FFD,
            pos + source[pos..].chars().next().map_or(0, char::len_utf8),
        )
    }
}
