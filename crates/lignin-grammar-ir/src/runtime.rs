//! Validated lexer and host-side tables for native JIT and WebAssembly parsers.
mod semantics;

use crate::{CompiledDelimited, CompiledDfa, CompiledGrammarIr, LirModule};
use rkyv::{Archive, Deserialize, Serialize};
use std::collections::BTreeMap;
pub const HOST_SECTION: &str = "lignin.host.v10";

mod lexer;
pub use lexer::Lexer;

#[derive(Clone, Debug, Archive, Serialize, Deserialize)]
pub struct TokenMeta {
    pub kind: u16,
    pub is_trivia: bool,
    pub is_virtual: bool,
    pub trivia_kind: u8,
    pub has_newline: bool,
    pub newline_if_contains: Option<String>,
    pub is_dynamic: bool,
}

#[derive(Archive, Serialize, Deserialize)]
pub struct ParserTables {
    pub predicates: Vec<lignin_base::peg::Op>,
    pub rewrite: crate::compiled::CompiledRewrite,
    pub contexts: Vec<(u16, u8, bool)>,
    pub mode_dfas: Vec<CompiledDfa>,
    pub token_meta: BTreeMap<u16, TokenMeta>,
    pub delimited: Vec<Vec<(u16, CompiledDelimited)>>,
    pub has_lexical_asi: bool,
    pub asi_token: u16,
    pub asi_triggers: Vec<u16>,
    pub anchor_slots: BTreeMap<u16, Vec<usize>>,
    pub non_erased_boundary_rules: Vec<u16>,
    pub recovery_delimiters: Vec<(u16, u16)>,
    pub tables: Vec<Vec<u32>>,
    pub strings: Vec<String>,
    pub static_kinds: BTreeMap<u16, String>,
    pub rule_exports: BTreeMap<u16, String>,
    pub schema: BTreeMap<u16, (String, Vec<(String, usize)>)>,
}
impl ParserTables {
    pub fn from_lir(lir: &LirModule, compiled: Option<&CompiledGrammarIr>) -> Self {
        let mut token_meta = BTreeMap::new();
        let mut delimited = Vec::new();
        let mut static_kinds = BTreeMap::new();
        let mut non_erased_boundary_rules = Vec::new();
        let mode_dfas = if let Some(c) = compiled {
            for t in &c.tokens {
                if let Some(st) = &t.static_text {
                    static_kinds.insert(t.kind, st.clone());
                }
                let meta = TokenMeta {
                    kind: t.kind,
                    is_trivia: t.is_trivia,
                    is_virtual: t.is_virtual,
                    trivia_kind: t.trivia_kind,
                    has_newline: t.has_newline,
                    newline_if_contains: t.newline_if_contains.clone(),
                    is_dynamic: t.static_text.is_none() && !t.is_trivia && !t.is_virtual,
                };
                token_meta.insert(t.kind, meta);
            }
            for r in &c.rules {
                if let Some((is_erased, _)) = &r.boundary_target
                    && !*is_erased
                {
                    non_erased_boundary_rules.push(r.syntax_kind);
                }
            }
            delimited = c.modes.iter().map(|m| m.delimited.clone()).collect();
            c.modes.iter().map(|m| m.dfa.clone()).collect()
        } else {
            vec![]
        };

        let mut rule_exports = BTreeMap::new();
        for f in &lir.functions {
            if f.rule_kind != 0 && f.params.is_empty() {
                rule_exports
                    .entry(f.rule_kind)
                    .or_insert_with(|| f.name.clone());
            }
        }
        Self {
            predicates: lir.predicates.clone(),
            contexts: compiled
                .map(CompiledGrammarIr::context_rules)
                .unwrap_or_default(),
            rewrite: compiled
                .map(CompiledGrammarIr::rewrite_syntax)
                .unwrap_or_default(),
            rule_exports,
            mode_dfas,
            token_meta,
            delimited,
            has_lexical_asi: lir.has_lexical_asi,
            asi_token: lir.asi_token,
            asi_triggers: lir.asi_triggers.clone(),
            anchor_slots: compiled
                .map(|c| c.boundary_anchor_slots())
                .unwrap_or_default(),
            non_erased_boundary_rules,
            recovery_delimiters: lir.recovery_delimiters.clone(),
            tables: lir.tables.clone(),
            strings: lir.strings.clone(),
            static_kinds,

            schema: compiled
                .into_iter()
                .flat_map(|c| &c.node_schemas)
                .map(|s| {
                    (
                        s.syntax_kind,
                        (
                            s.name.clone(),
                            s.fields
                                .iter()
                                .map(|f| (f.name.clone(), f.slot_index))
                                .collect(),
                        ),
                    )
                })
                .collect(),
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, String> {
        rkyv::to_bytes::<rkyv::rancor::Error>(self)
            .map(|b| b.to_vec())
            .map_err(|e| e.to_string())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut aligned = rkyv::util::AlignedVec::<16>::new();
        aligned.extend_from_slice(bytes);
        let host =
            rkyv::from_bytes::<Self, rkyv::rancor::Error>(&aligned).map_err(|e| e.to_string())?;
        if host.delimited.len() != host.mode_dfas.len()
            || host.delimited.iter().flatten().any(|(_, d)| {
                d.close_quote.is_empty()
                    || (d.count_char == 0 && d.open_prefix.is_empty())
                    || (d.count_char != 0
                        && (!d.count_char.is_ascii()
                            || !d.close_quote.is_ascii()
                            || d.close_quote.len() != 1))
            })
        {
            return Err("invalid delimited token table".into());
        }
        for dfa in &host.mode_dfas {
            let n = dfa.states.len();
            if n > u16::MAX as usize
                || dfa.category_next.keys().any(|&s| s as usize >= n)
                || dfa.accept.len() != n
                || dfa.non_ascii_next.len() != n
                || dfa.xid_start_next.len() != n
                || dfa.xid_continue_next.len() != n
                || dfa
                    .unicode_next
                    .keys()
                    .any(|&(state, ch)| state as usize >= n || ch.is_ascii())
                || dfa
                    .states
                    .iter()
                    .flatten()
                    .chain(&dfa.non_ascii_next)
                    .chain(&dfa.xid_start_next)
                    .chain(&dfa.xid_continue_next)
                    .chain(dfa.category_next.values().flatten())
                    .chain(dfa.unicode_next.values())
                    .any(|&v| v != u16::MAX && v as usize >= n)
            {
                return Err("invalid lexer transition table".into());
            }
        }
        if host
            .predicates
            .iter()
            .any(|op| !op.valid(&host.predicates, host.strings.len()))
        {
            return Err("invalid PEG instruction".into());
        }
        Ok(host)
    }
}
