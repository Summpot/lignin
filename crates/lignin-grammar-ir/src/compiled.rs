//! CompiledGrammarIr：模板展开、Token 反查、多 Mode 无状态 DFA、FIRST/FOLLOW、AST Schema 与 SemFactTables

use std::collections::{BTreeMap, BTreeSet};

use crate::surface::{LayoutMetricKind, LayoutRuleKind, MisalignKind, PeekPat};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledGrammarIr {
    pub language_name: String,
    pub grammar_hash_hex: String,
    pub tokens: Vec<CompiledToken>,
    pub virtual_tokens: Vec<(String, u16)>,
    pub token_kind_by_name: BTreeMap<String, u16>,
    pub dfa: CompiledDfa,
    pub modes: Vec<CompiledMode>,
    pub mode_id_by_name: BTreeMap<String, u16>,
    pub asi: Option<CompiledAsi>,
    pub rules: Vec<CompiledRule>,
    pub node_schemas: Vec<CompiledNodeSchema>,
    pub root_rule: Option<String>,
    pub sem_tables: CompiledSemTables,
    pub first_sets: BTreeMap<String, BTreeSet<u16>>,
    pub follow_sets: BTreeMap<String, BTreeSet<u16>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledAsi {
    pub token_kind: u16,
    pub triggers: Vec<u16>,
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
    pub is_virtual: bool,
    pub trivia_kind: u8,
    pub has_newline: bool,
    pub newline_if_contains: Option<String>,
    pub static_text: Option<String>,
    pub regex: Option<String>,
    pub delimited: Option<CompiledDelimited>,
    pub simd_hint: SimdScanHint,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledMode {
    pub id: u16,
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
pub struct CompiledLayoutBlock {
    pub metric: LayoutMetricKind,
    pub rule: LayoutRuleKind,
    pub close_on: Vec<u16>,
    pub open_kind: u16,
    pub close_kind: u16,
    pub on_misalign: MisalignKind,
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
    pub layout_block: Option<CompiledLayoutBlock>,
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
    WithLexMode { mode_id: u16, items: Vec<CompiledSeqItem> },
    Virtual { kind: u16, anchor_before_trivia: bool, when_flags: u8 },
}

/// `CompiledSeqItem::Virtual::when_flags` 位常量
pub struct VirtualWhenFlags;
impl VirtualWhenFlags {
    pub const HAS_PRECEDING_NEWLINE: u8 = 1 << 0;
    pub const AT_EOF: u8 = 1 << 1;
    pub const AT_LAYOUT_CLOSE: u8 = 1 << 2;
    pub const ALWAYS: u8 = 1 << 3;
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
