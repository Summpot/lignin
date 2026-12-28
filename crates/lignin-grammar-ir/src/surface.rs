//! SurfaceGrammarIr：完整 `.lig` 表面语法 AST（规格 02 & 04）
//! 已移除旧式 `filter` / `pipeline` / `:push` / `:pop` / `:switch`，
//! 对齐无状态按需词法 + 解析器驱动上下文（`virtual-token`、`asi`、`@layout-block`、`with-lex-mode`、`virtual`）。

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SurfaceGrammarIr {
    pub name: Option<String>,
    pub imports: Vec<ImportForm>,
    pub lexers: Vec<LexerForm>,
    pub asi: Option<AsiForm>,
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
    /// 一等零宽虚拟 Token 声明（不进入任何 Stage 1 DFA 转移表，规格 02 §2.1）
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
    pub is_trivia: bool,
    /// Trivia 是否总是触发 `has_preceding_newline`（如 `(trivia NEWLINE #rx"\r?\n" :newline true)`）
    pub newline: bool,
    /// Trivia 若包含指定子串则触发 `has_preceding_newline`（如块注释 `:newline-if-contains "\n"`）
    pub newline_if_contains: Option<String>,
    /// 记录是否检测到被禁止的旧式状态栈动作（`:push`/`:pop`/`:switch`），供静态校验 #3 报告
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

/// 顶层词法触发型自动分号插入声明（如 Go ASI，规格 02 §2.3D）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AsiForm {
    pub mode: AsiMode,
    pub token: String,
    pub triggers: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LayoutMetricKind {
    #[default]
    CpythonDualTab8,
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

/// 作用域绑定布局块元数据 `(@layout-block ...)`（规格 02 §2.3C）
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeForm {
    pub name: String,
    pub ctx_params: Vec<CtxParam>,
    pub boundary: Option<BoundaryAnnotation>,
    pub layout_block: Option<LayoutBlockAnnotation>,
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
    /// 解析器驱动词法模式切换 `(with-lex-mode <mode> <body...>)`
    WithLexMode {
        mode: String,
        items: Vec<RuleItem>,
    },
    /// 语法驱动型零宽虚拟 Token `(virtual KIND :anchor before-trivia|at-token :when <pred>)`
    Virtual {
        kind: String,
        anchor_before_trivia: bool,
        when: Option<String>,
    },
    /// 序列内局部守卫 `(guard <pred> <item...>)`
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
pub struct ScopeForm {
    pub name: String,
    pub raw_entries: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypingForm {
    pub name: String,
    pub raw_entries: Vec<String>,
}
