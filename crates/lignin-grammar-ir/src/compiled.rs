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
#[cfg_attr(
    feature = "wasm-tables",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub struct CompiledDelimited {
    pub open_prefix: String,
    pub close_quote: String,
    pub count_char: u8,
    pub min_count: usize,
    pub nested: bool,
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
#[cfg_attr(
    feature = "wasm-tables",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub struct CompiledDfa {
    /// 每个状态 128 项 ASCII 转移（u16::MAX 表示无转移）
    pub states: Vec<[u16; 128]>,
    /// 每个状态的通用非 ASCII 转移（>= 0x80）
    pub non_ascii_next: Vec<u16>,
    /// 非 ASCII Unicode XID_Start 等价类转移（PEP 3131 / Go Unicode 标识符）
    pub xid_start_next: Vec<u16>,
    /// 非 ASCII Unicode XID_Continue 等价类转移
    pub xid_continue_next: Vec<u16>,
    /// 每个状态的接受 TokenKind（u16::MAX 表示非接受态）
    pub accept: Vec<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompiledRuleKind {
    Node,
    Choice,
    Pratt,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledCtxParam {
    pub name: String,
    pub bit: u8,
    pub default: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledValidateLhs {
    pub field_slot: usize,
    pub allowed_kinds: Vec<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrattFixity {
    Prefix,
    Postfix,
    InfixLeft,
    InfixRight,
    InfixNone,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledPrattPrec {
    pub fixity: PrattFixity,
    pub bp: u32,
    pub op_name: String,
    pub op_kind: u16,
    pub tokens: Vec<u16>,
    pub postfix_rule: Option<String>,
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
    pub boundary_anchor: Vec<String>,
    pub layout_block: Option<CompiledLayoutBlock>,
    pub contributes_interface: bool,
    pub ctx_params: Vec<CompiledCtxParam>,
    pub validate_lhs: Option<CompiledValidateLhs>,
    pub is_ctx_reset: bool,
    pub ctx_hazard_mask: u8,
    pub body: CompiledRuleBody,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompiledRuleBody {
    Sequence(Vec<CompiledSeqItem>),
    Choice(Vec<CompiledBranch>),
    Pratt {
        atoms: Vec<CompiledBranch>,
        precs: Vec<CompiledPrattPrec>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompiledSeqItem {
    Token {
        kind: u16,
        required: bool,
    },
    TokText {
        kind: u16,
        text: String,
    },
    Rule {
        name: String,
        syntax_kind: u16,
        required: bool,
    },
    CallWithCtx {
        name: String,
        syntax_kind: u16,
        ctx_overrides: Vec<(u8, bool)>,
        required: bool,
    },
    Optional(Box<CompiledSeqItem>),
    /// 规范化内联可选多元素组 `(? (seq ...))` 为独立可选子槽位，防父节点槽位漂移（规格 03 §1.3）
    OptionalGroup {
        group_kind: u16,
        items: Vec<CompiledSeqItem>,
    },
    RepeatZero {
        item: Box<CompiledSeqItem>,
        list_kind: u16,
    },
    RepeatOne {
        item: Box<CompiledSeqItem>,
        list_kind: u16,
    },
    Seq(Vec<CompiledSeqItem>),
    Alt(Vec<CompiledSeqItem>),
    Field {
        name: String,
        item: Box<CompiledSeqItem>,
    },
    Guard {
        pred: String,
        item: Box<CompiledSeqItem>,
    },
    WithLexMode {
        mode_id: u16,
        items: Vec<CompiledSeqItem>,
    },
    Virtual {
        kind: u16,
        anchor_before_trivia: bool,
        when_flags: u8,
        peek_kind: Option<u16>,
    },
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
    /// 若该字段位于规范化 `OptionalGroup` 内，记录组内子槽位下标
    pub sub_slot_index: Option<usize>,
    pub type_name: String,
    pub is_token: bool,
    pub cardinality: FieldCardinality,
    /// 供重写守卫一使用的表达式最小绑定优先级与上下文禁令掩码
    pub min_bp: u16,
    pub ctx_mask: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledNodeSchema {
    pub name: String,
    pub syntax_kind: u16,
    pub is_choice: bool,
    pub fields: Vec<CompiledNodeField>,
    pub variants: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompiledScopeAction {
    OpenScope {
        tag: String,
    },
    Declare {
        name_slot: u16,
        namespace: String,
        entity_kind: String,
        visibility: String,
    },
    Reference {
        name_slot: u16,
        namespace: String,
    },
    Import {
        path_slot: u16,
        is_star: bool,
    },
    Export {
        name_slot: u16,
    },
    MemberAccess {
        recv_slot: u16,
        member_slot: u16,
    },
    NarrowingGuard {
        cond_slot: u16,
        body_slot: u16,
    },
    Raw {
        desc: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledScopeRule {
    pub name: String,
    pub node_kind: u16,
    pub action: CompiledScopeAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompiledTypingAction {
    Literal { builtin: String },
    Annotation { type_slot: u16 },
    CallReturn { callee_slot: u16 },
    MemberType { recv_slot: u16, member_slot: u16 },
    AssignFlow { lhs_slot: u16, rhs_slot: u16 },
    SelfAttrWrite { attr_slot: u16, rhs_slot: u16 },
    Raw { desc: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledTypingRule {
    pub name: String,
    pub node_kind: u16,
    pub action: CompiledTypingAction,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct CompiledSemTables {
    pub trait_impls: Vec<CompiledTraitImpl>,
    pub scope_rules: Vec<CompiledScopeRule>,
    pub typing_rules: Vec<CompiledTypingRule>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledTraitImpl {
    pub trait_name: String,
    pub node_name: String,
    pub node_kind: u16,
    pub methods: Vec<(String, String)>,
}

impl CompiledGrammarIr {
    /// 声明节点种类到复合锚点槽位的映射。相同块规则可以由多个声明共享。
    pub fn boundary_anchor_slots(&self) -> BTreeMap<u16, Vec<usize>> {
        self.rules
            .iter()
            .filter(|r| r.boundary_target.is_some())
            .map(|r| {
                let schema = self
                    .node_schemas
                    .iter()
                    .find(|schema| schema.syntax_kind == r.syntax_kind);
                let slots = r
                    .boundary_anchor
                    .iter()
                    .filter_map(|name| {
                        schema?
                            .fields
                            .iter()
                            .find(|field| field.name == *name)
                            .map(|field| field.slot_index)
                    })
                    .collect();
                (r.syntax_kind, slots)
            })
            .collect()
    }
}
