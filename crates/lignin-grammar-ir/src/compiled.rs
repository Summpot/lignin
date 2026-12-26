//! CompiledGrammarIr：模板展开、Token 反查、DFA、FIRST/FOLLOW、AST Schema 与 SemFactTables

use std::collections::{BTreeMap, BTreeSet};

use crate::surface::PeekPat;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledGrammarIr {
    pub language_name: String,
    pub grammar_hash_hex: String,
    pub tokens: Vec<CompiledToken>,
    pub token_kind_by_name: BTreeMap<String, u16>,
    pub dfa: CompiledDfa,
    pub modes: Vec<CompiledMode>,
    pub pipelines: Vec<String>,
    pub rules: Vec<CompiledRule>,
    pub node_schemas: Vec<CompiledNodeSchema>,
    pub root_rule: Option<String>,
    pub sem_tables: CompiledSemTables,
    pub first_sets: BTreeMap<String, BTreeSet<u16>>,
    pub follow_sets: BTreeMap<String, BTreeSet<u16>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimdScanHint {
    None,
    AsciiWs,
    AsciiWsNl,
    AsciiIdent,
    AsciiDigits,
    UntilByte(u8),
    UntilAny2(u8, u8),
    UntilAny3(u8, u8, u8),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledDelimited {
    pub open_prefix: String,
    pub close_quote: String,
    pub count_char: u8,
    pub min_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledToken {
    pub kind: u16,
    pub name: String,
    pub is_trivia: bool,
    pub trivia_kind: u8,
    pub static_text: Option<String>,
    pub regex: Option<String>,
    pub delimited: Option<CompiledDelimited>,
    pub simd_hint: SimdScanHint,
    pub push_mode: Option<String>,
    pub pop_mode: bool,
    pub switch_mode: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledMode {
    pub name: String,
    pub extends: Option<String>,
    pub dfa: CompiledDfa,
    pub token_kinds: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledDfa {
    /// 每个状态 128 项 ASCII 转移（u16::MAX 表示无转移）
    pub states: Vec<[u16; 128]>,
    /// 每个状态的非 ASCII 转移
    pub non_ascii_next: Vec<u16>,
    /// 每个状态的接受 TokenKind（u16::MAX 表示非接受态）
    pub accept: Vec<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompiledRuleKind {
    Node,
    Choice,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledRule {
    pub name: String,
    pub kind: CompiledRuleKind,
    pub syntax_kind: u16,
    pub is_list: bool,
    pub recover_until: Vec<u16>,
    pub recover_consume: bool,
    pub boundary_target: Option<(bool, String)>,
    pub contributes_interface: bool,
    pub body: CompiledRuleBody,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompiledRuleBody {
    Sequence(Vec<CompiledSeqItem>),
    Choice(Vec<CompiledBranch>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompiledSeqItem {
    Token { kind: u16, required: bool },
    TokText { kind: u16, text: String },
    Rule { name: String, syntax_kind: u16, required: bool },
    Optional(Box<CompiledSeqItem>),
    RepeatZero { item: Box<CompiledSeqItem>, list_kind: u16 },
    RepeatOne { item: Box<CompiledSeqItem>, list_kind: u16 },
    Seq(Vec<CompiledSeqItem>),
    Alt(Vec<CompiledSeqItem>),
    Field { name: String, item: Box<CompiledSeqItem> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledBranch {
    pub peek: Vec<PeekPat>,
    pub ctx_cond: Option<String>,
    pub target_rule: String,
    pub target_kind: u16,
    pub first_tokens: BTreeSet<u16>,
    pub is_try: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldCardinality {
    Required,
    Optional,
    List,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledNodeField {
    pub name: String,
    pub rust_name: String,
    pub slot_index: usize,
    pub type_name: String,
    pub is_token: bool,
    pub cardinality: FieldCardinality,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledNodeSchema {
    pub name: String,
    pub syntax_kind: u16,
    pub is_choice: bool,
    pub fields: Vec<CompiledNodeField>,
    pub variants: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct CompiledSemTables {
    pub trait_impls: Vec<CompiledTraitImpl>,
    pub scope_rules: Vec<(String, String)>,
    pub typing_rules: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledTraitImpl {
    pub trait_name: String,
    pub node_name: String,
    pub node_kind: u16,
    pub methods: Vec<(String, String)>,
}
