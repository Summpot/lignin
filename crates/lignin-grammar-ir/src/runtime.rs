//! Validated lexer and host-side tables for native JIT and WebAssembly parsers.
mod semantics;

use crate::{CompiledDelimited, CompiledDfa, CompiledGrammarIr, LirModule};
use rkyv::{Archive, Deserialize, Serialize};
use std::collections::BTreeMap;
pub const HOST_SECTION: &str = "lignin.host.v7";

#[derive(Clone, Debug, Archive, Serialize, Deserialize)]
pub struct TokenMeta {
    pub kind: u16,
    pub is_trivia: bool,
    pub is_virtual: bool,
    pub trivia_kind: u8,
    pub has_newline: bool,
    pub newline_if_contains: Option<String>,
    pub is_dynamic: bool,
    pub delimited: Option<CompiledDelimited>,
}

#[derive(Archive, Serialize, Deserialize)]
pub struct ParserTables {
    pub predicates: Vec<lignin_base::peg::Op>,
    pub rewrite: crate::compiled::CompiledRewrite,
    pub contexts: Vec<(u16, u8, bool)>,
    pub dfa: CompiledDfa,
    pub mode_dfas: Vec<CompiledDfa>,
    pub token_meta: BTreeMap<u16, TokenMeta>,
    pub delimited_metas: Vec<TokenMeta>,
    pub has_lexical_asi: bool,
    pub asi_token: u16,
    pub asi_triggers: Vec<u16>,
    pub anchor_slots: BTreeMap<u16, Vec<usize>>,
    pub non_erased_boundary_rules: Vec<u16>,
    pub delim_open_kinds: Vec<u16>,
    pub delim_close_kinds: Vec<u16>,
    pub tables: Vec<Vec<u32>>,
    pub strings: Vec<String>,
    pub static_kinds: BTreeMap<u16, String>,
    pub rule_exports: BTreeMap<u16, String>,
    pub schema: BTreeMap<u16, (String, Vec<(String, usize)>)>,
}
impl ParserTables {
    pub fn from_lir(lir: &LirModule, compiled: Option<&CompiledGrammarIr>) -> Self {
        let mut token_meta = BTreeMap::new();
        let mut delimited_metas = Vec::new();
        let mut static_kinds = BTreeMap::new();
        let mut non_erased_boundary_rules = Vec::new();
        let mut delim_open_kinds = Vec::new();
        let mut delim_close_kinds = Vec::new();
        let (dfa, mode_dfas) = if let Some(c) = compiled {
            for t in &c.tokens {
                if let Some(st) = &t.static_text {
                    static_kinds.insert(t.kind, st.clone());
                    if matches!(st.as_str(), "(" | "[" | "{") {
                        delim_open_kinds.push(t.kind);
                    } else if matches!(st.as_str(), ")" | "]" | "}") {
                        delim_close_kinds.push(t.kind);
                    }
                }
                let meta = TokenMeta {
                    kind: t.kind,
                    is_trivia: t.is_trivia,
                    is_virtual: t.is_virtual,
                    trivia_kind: t.trivia_kind,
                    has_newline: t.has_newline,
                    newline_if_contains: t.newline_if_contains.clone(),
                    is_dynamic: t.static_text.is_none() && !t.is_trivia && !t.is_virtual,
                    delimited: t.delimited.clone(),
                };
                if meta.delimited.is_some() {
                    delimited_metas.push(meta.clone());
                }
                token_meta.insert(t.kind, meta);
            }
            for r in &c.rules {
                if let Some((is_erased, _)) = &r.boundary_target
                    && !*is_erased
                {
                    non_erased_boundary_rules.push(r.syntax_kind);
                }
            }
            let mdfas = c.modes.iter().map(|m| m.dfa.clone()).collect();
            (c.dfa.clone(), mdfas)
        } else {
            (
                CompiledDfa {
                    states: vec![],
                    non_ascii_next: vec![],
                    xid_start_next: vec![],
                    xid_continue_next: vec![],
                    unicode_next: Default::default(),
                    accept: vec![],
                },
                vec![],
            )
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
            dfa,
            mode_dfas,
            token_meta,
            delimited_metas,
            has_lexical_asi: lir.has_lexical_asi,
            asi_token: lir.asi_token,
            asi_triggers: lir.asi_triggers.clone(),
            anchor_slots: compiled
                .map(|c| c.boundary_anchor_slots())
                .unwrap_or_default(),
            non_erased_boundary_rules,
            delim_open_kinds,
            delim_close_kinds,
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
        for dfa in std::iter::once(&host.dfa).chain(&host.mode_dfas) {
            let n = dfa.states.len();
            if n > u16::MAX as usize
                || dfa.accept.len() != n
                || dfa.non_ascii_next.len() != n
                || dfa.xid_start_next.len() != n
                || dfa.xid_continue_next.len() != n
                || dfa
                    .unicode_next
                    .iter()
                    .any(|(ch, row)| ch.is_ascii() || row.len() != n)
                || dfa
                    .states
                    .iter()
                    .flatten()
                    .chain(&dfa.non_ascii_next)
                    .chain(&dfa.xid_start_next)
                    .chain(&dfa.xid_continue_next)
                    .chain(dfa.unicode_next.values().flatten())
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
