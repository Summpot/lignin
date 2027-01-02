//! Abstract syntax of `.lig` grammars.
//!
//! The lexer scans on demand. The parser controls lexical modes, layout blocks and virtual tokens
//! through `with-lex-mode`, `@layout-block`, `virtual-token`, `asi` and `virtual`.

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SurfaceGrammarIr {
    pub name: Option<String>,
    pub base: Option<BaseGrammar>,
    pub imports: Vec<ImportForm>,
    pub lexers: Vec<LexerForm>,
    pub asi: Option<AsiForm>,
    pub recovery_delimiters: Vec<(String, String)>,
    pub highlights: Vec<HighlightForm>,
    pub predicates: Vec<PredicateForm>,
    pub nodes: Vec<NodeForm>,
    pub choices: Vec<ChoiceForm>,
    pub pratts: Vec<PrattForm>,
    pub templates: Vec<TemplateForm>,
    pub rewrite_entries: Vec<String>,
    pub trait_impls: Vec<TraitImplForm>,
    pub scopes: Vec<SemanticForm>,
    pub typings: Vec<SemanticForm>,
}

/// (highlight (default ROLE) (tokens ROLE TOKEN ...)
///            (rule ROLE TOKEN STEP ...))
/// A role of `none` suppresses a span. Context rules match inside out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HighlightForm {
    Default(Option<crate::HighlightKind>),
    Tokens(Option<crate::HighlightKind>, Vec<String>),
    Rule {
        role: Option<crate::HighlightKind>,
        token: Option<String>,
        path: Vec<HighlightSelector>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HighlightSelector {
    Any,
    Node(String),
    Field(String, String),
    First(String),
    Has(String, String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseGrammar {
    pub path: String,
    pub omit_tokens: Vec<String>,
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
    /// Zero-width virtual tokens have no transitions in the Stage 1 DFA.
    pub virtual_tokens: Vec<String>,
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
    pub trivia_kind: Option<lignin_base::TriviaKind>,
    /// Whether this trivia always sets `has_preceding_newline`, as in `:newline true`.
    pub newline: bool,
    /// Set `has_preceding_newline` only when the trivia contains this substring, as in
    /// `:newline-if-contains "\n"` for block comments.
    pub newline_if_contains: Option<String>,
    /// Flags `:push`, `:pop` and `:switch` for rejection as implicit lexer stack changes.
    pub forbidden_stack_action: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenPattern {
    Literal(String),
    Regex(String),
    Delimited {
        open: String,
        close: String,
        nested: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsiMode {
    Lexical,
}

/// Top-level rule for lexical automatic semicolon insertion (ASI), as used by Go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AsiForm {
    pub mode: AsiMode,
    pub token: String,
    pub triggers: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LayoutMetricKind {
    #[default]
    DualTab8,
    Col1,
    ByteCol,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LayoutRuleKind {
    #[default]
    StrictGreater,
    AlignFirstToken,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MisalignKind {
    #[default]
    ConvergeTop,
    ErrorOnly,
}

/// Layout rules scoped to a block by `(@layout-block ...)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutBlockAnnotation {
    pub metric: LayoutMetricKind,
    pub rule: LayoutRuleKind,
    pub close_on: Vec<String>,
    pub open: String,
    pub close: String,
    pub on_misalign: MisalignKind,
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
    pub nested: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PredicateForm {
    pub name: String,
    pub param: Option<RuleParam>,
    pub body: RuleItem,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleParam {
    pub name: String,
    pub ty: ParamType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamType {
    Scalar,
    Text,
    Symbols,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeForm {
    pub param: Option<RuleParam>,
    pub cut_after: Option<usize>,
    pub symbol_scope: bool,
    pub name: String,
    /// Binding power of a non-operator expression such as a lambda.
    pub binding_power: Option<u32>,
    pub ctx_params: Vec<CtxParam>,
    pub boundary: Option<BoundaryAnnotation>,
    pub layout_block: Option<LayoutBlockAnnotation>,
    /// List field whose iterations may be reparsed independently.
    pub reparse_list: Option<String>,
    pub contributes_interface: bool,
    pub recover: Option<RecoverAnnotation>,
    pub validate_lhs: Option<ValidateLhsAnnotation>,
    pub covers: Vec<Vec<String>>,
    pub items: Vec<RuleItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceForm {
    pub param: Option<RuleParam>,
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
    Guard {
        peek: Vec<PeekPat>,
        ctx_cond: Option<String>,
    },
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
    pub param: Option<RuleParam>,
    pub name: String,
    pub ctx_params: Vec<CtxParam>,
    /// Boolean context permitting Pratt operators across a line break.
    pub line_continuation: Option<String>,
    pub atoms: Vec<ChoiceBranch>,
    pub precs: Vec<PrattPrec>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrattPrec {
    pub fixity: String,
    pub bp: u32,
    pub assoc: Option<String>,
    pub unless: Option<String>,
    /// A lookahead or layout predicate, evaluated before consuming the operator.
    pub when: Option<String>,
    pub op_name: String,
    pub suffix: Option<String>,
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
    Number(u32),
    Literal(String),
    TokenOrRule(String),
    TokText {
        kind: String,
        text: String,
    },
    Field {
        name: String,
        rule: Box<RuleItem>,
    },
    Optional(Box<RuleItem>),
    RepeatZero(Box<RuleItem>),
    RepeatOne(Box<RuleItem>),
    Seq(Vec<RuleItem>),
    Alt(Vec<RuleItem>),
    /// Parser-controlled lexer mode switch `(with-lex-mode <mode> <body...>)`.
    WithLexMode {
        mode: String,
        items: Vec<RuleItem>,
    },
    /// Zero-width token emitted by `(virtual KIND :anchor before-trivia|at-token :when <pred>)`.
    Virtual {
        kind: String,
        anchor_before_trivia: bool,
        when: Option<String>,
    },
    /// Local guard within a sequence, written as `(guard <pred> <item...>)`.
    Guard {
        pred: String,
        item: Box<RuleItem>,
    },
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
pub struct SemanticForm {
    pub name: String,
    pub entries: Vec<SemanticEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemanticEntry {
    pub action: String,
    pub node: String,
    pub args: Vec<String>,
    pub options: std::collections::BTreeMap<String, String>,
}
