//! SurfaceGrammarIr：完整 `.lig` 表面语法 AST（规格 02 & 04）

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SurfaceGrammarIr {
    pub name: Option<String>,
    pub imports: Vec<ImportForm>,
    pub lexers: Vec<LexerForm>,
    pub pipelines: Vec<String>,
    pub filters: Vec<FilterForm>,
    pub nodes: Vec<NodeForm>,
    pub choices: Vec<ChoiceForm>,
    pub pratts: Vec<PrattForm>,
    pub templates: Vec<TemplateForm>,
    pub trait_impls: Vec<TraitImplForm>,
    pub scopes: Vec<ScopeForm>,
    pub typings: Vec<TypingForm>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportForm {
    pub path: String,
    pub items: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct LexerForm {
    pub modes: Vec<ModeForm>,
    pub trivia: Vec<TokenForm>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModeForm {
    pub name: String,
    pub extends: Option<String>,
    pub tokens: Vec<TokenForm>,
    pub trivia: Vec<TokenForm>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenForm {
    pub name: String,
    pub pattern: TokenPattern,
    pub push_mode: Option<String>,
    pub pop_mode: bool,
    pub switch_mode: Option<String>,
    pub is_trivia: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenPattern {
    Literal(String),
    Regex(String),
    Delimited { open: String, close: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterForm {
    pub name: String,
    pub states: Vec<FilterStateVar>,
    pub consts: Vec<FilterConst>,
    pub rules: Vec<FilterRule>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterStateVar {
    pub name: String,
    pub ty: String,
    pub init: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterConst {
    pub name: String,
    pub ty: String,
    pub items: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterRule {
    pub kind: FilterRuleKind,
    pub body_forms: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilterRuleKind {
    Demote { token: String, has_when: bool },
    BeforeEmit { has_when: bool },
    On { pattern: String, has_when: bool },
    Default,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CtxParam {
    pub name: String,
    pub ty: String,
    pub default: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundaryMode {
    Erased,
    InterfaceContainer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundaryAnnotation {
    pub mode: BoundaryMode,
    pub target: String,
    pub anchor: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoverAnnotation {
    pub until: Vec<String>,
    pub consume: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidateLhsAnnotation {
    pub field: String,
    pub allowed: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeForm {
    pub name: String,
    pub ctx_params: Vec<CtxParam>,
    pub boundary: Option<BoundaryAnnotation>,
    pub contributes_interface: bool,
    pub recover: Option<RecoverAnnotation>,
    pub validate_lhs: Option<ValidateLhsAnnotation>,
    pub items: Vec<RuleItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceForm {
    pub name: String,
    pub ctx_params: Vec<CtxParam>,
    pub boundary: Option<BoundaryAnnotation>,
    pub recover: Option<RecoverAnnotation>,
    pub branches: Vec<ChoiceBranch>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceBranch {
    pub kind: ChoiceBranchKind,
    pub item: RuleItem,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChoiceBranchKind {
    Default,
    Guard { peek: Vec<PeekPat>, ctx_cond: Option<String> },
    Try,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeekPat {
    Wildcard,
    Literal(String),
    TokenKind(String),
    TokText { kind: String, text: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrattForm {
    pub name: String,
    pub ctx_params: Vec<CtxParam>,
    pub atoms: Vec<ChoiceBranch>,
    pub precs: Vec<PrattPrec>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrattPrec {
    pub fixity: String,
    pub bp: u32,
    pub assoc: Option<String>,
    pub op_name: String,
    pub tokens: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplateForm {
    pub name: String,
    pub params: Vec<TemplateParam>,
    pub is_pub: bool,
    pub body: Vec<RuleItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplateParam {
    pub name: String,
    pub ty: Option<String>,
    pub default: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleItem {
    Literal(String),
    TokenOrRule(String),
    TokText { kind: String, text: String },
    Field { name: String, rule: Box<RuleItem> },
    Optional(Box<RuleItem>),
    RepeatZero(Box<RuleItem>),
    RepeatOne(Box<RuleItem>),
    Seq(Vec<RuleItem>),
    Alt(Vec<RuleItem>),
    Call {
        name: String,
        args: Vec<RuleItem>,
        named: Vec<(String, String)>,
    },
    WhenCt {
        flag: String,
        items: Vec<RuleItem>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraitImplForm {
    pub trait_name: String,
    pub target_node: String,
    pub methods: Vec<TraitMethodForm>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraitMethodForm {
    pub name: String,
    pub ret_type: String,
    pub body_expr: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeForm {
    pub name: String,
    pub raw_entries: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypingForm {
    pub name: String,
    pub raw_entries: Vec<String>,
}
