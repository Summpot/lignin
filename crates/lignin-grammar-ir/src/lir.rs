//! Parser LIR and its verifier. The structured instructions fall into six groups.
//!
//! Groups 4 through 6 let the parser control on-demand lexing, scoped layout, lookahead and
//! virtual tokens. A 24-byte `ParseCheckpoint` supports rollback. Layout guards keep recovery
//! from skipping into an enclosing block.

use thiserror::Error;

#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LirType {
    U32,
    U64,
}

#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AluOp {
    Add,
    Sub,
    SatSub,
    And,
    Or,
    Xor,
    Shl,
    Shr,
}

#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// The seven SIMD scanning primitives.
#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SimdScanOp {
    AsciiWs,
    AsciiWsNl,
    AsciiIdent,
    AsciiDigits,
    UntilByte(u8),
    UntilAny2(u8, u8),
    UntilAny3(u8, u8, u8),
}

/// Group 4 actions for `LexModeOp`.
#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LexModeAction {
    /// Read the current lexer mode.
    Get,
    /// Set the lexer mode on entry to or exit from `with-lex-mode`.
    Set(u16),
    /// Look up `(src_pos, lex_mode, prev_kind)` in the four-entry scan cache.
    ScanCacheLookup,
}

/// Group 4 indentation metrics corresponding to `lignin_std::LayoutMetric`.
#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LirLayoutMetric {
    DualTab8 = 0,
    Col1 = 1,
    ByteCol = 2,
}

impl From<crate::LayoutMetricKind> for LirLayoutMetric {
    fn from(metric: crate::LayoutMetricKind) -> Self {
        match metric {
            crate::LayoutMetricKind::DualTab8 => Self::DualTab8,
            crate::LayoutMetricKind::Col1 => Self::Col1,
            crate::LayoutMetricKind::ByteCol => Self::ByteCol,
        }
    }
}

/// Group 4 rules for opening a layout block.
#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LirLayoutRule {
    StrictGreater = 0,
    AlignFirstToken = 1,
}

/// Group 4 policies for a dedent that matches no active indentation level.
#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LirMisalignPolicy {
    ConvergeTop = 0,
    ErrorOnly = 1,
}

/// Group 5 lookahead queries for `Peek`.
#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PeekQuery {
    /// Kind of the last consumed token, excluding intervening trivia.
    PreviousKind,
    Kind {
        lookahead: u8,
    },
    TextEq {
        lookahead: u8,
        str_id: u32,
    },
    /// Test `LayoutFlags`. Bits 0 through 3 indicate a preceding newline, adjacency to the
    /// previous token, a virtual semicolon and end of input, respectively.
    LayoutFlag {
        lookahead: u8,
        flag_mask: u16,
    },
}

#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecoveryAction {
    Push(u16),
    Pop,
    SkipBalanced { layout_guard: bool },
}

impl RecoveryAction {
    /// Numeric host call shared by native JIT and Wasm.
    pub fn operands(self) -> (i32, i32, i32) {
        match self {
            Self::Push(kind) => (0, kind.into(), 0),
            Self::Pop => (1, 0, 0),
            Self::SkipBalanced { layout_guard } => (2, 0, layout_guard.into()),
        }
    }
}

#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoundaryHookOp {
    Enter,
    Exit,
    TrySkipReuse,
}

#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LirModule {
    pub predicates: Vec<lignin_base::peg::Op>,
    pub language_name: String,
    pub root_func: String,
    pub mode_count: u16,
    pub recovery_delimiters: Vec<(u16, u16)>,
    pub has_lexical_asi: bool,
    pub asi_token: u16,
    pub asi_triggers: Vec<u16>,
    pub functions: Vec<LirFunction>,
    pub tables: Vec<Vec<u32>>,
    pub strings: Vec<String>,
}

#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LirFunction {
    pub name: String,
    pub rule_kind: u16,
    pub params: Vec<LirType>,
    pub locals: Vec<LirType>,
    pub ret: Option<LirType>,
    pub body: Vec<LirStmt>,
}

#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LirExpr {
    // 1. Scalar operations
    Const32(u32),
    Const64(u64),
    Alu(AluOp, Box<LirExpr>, Box<LirExpr>),
    /// Logical U32 operations. Nonzero is true, the result is 0 or 1,
    /// and the right operand is evaluated only if the left is inconclusive.
    AndThen(Box<LirExpr>, Box<LirExpr>),
    OrElse(Box<LirExpr>, Box<LirExpr>),
    Cmp(CmpOp, Box<LirExpr>, Box<LirExpr>),
    LocalGet(u16),
    Widen(Box<LirExpr>),
    Trunc(Box<LirExpr>),
    // 3. Read-only source and constant tables
    SrcByte(Box<LirExpr>),
    SrcSliceEq {
        offset: Box<LirExpr>,
        str_id: u32,
    },
    TableLoad {
        table_id: u32,
        index: Box<LirExpr>,
    },
    Scan {
        op: SimdScanOp,
        pos: Box<LirExpr>,
    },
    // 4. Contextual lexing and scoped layout queries
    LexModeOp(LexModeAction),
    /// Read the current `ctx_mask` as a `U32`.
    CtxMaskGet,
    /// Use the event buffer length as a `StartNode` marker for Pratt `Precede` and cover grammar
    /// `ReshapeEvents` operations.
    EventMark,
    /// Return 1 after pushing the layout frame and emitting `VirtualAtToken(open_kind)`. Return 0
    /// on failure or trap.
    LayoutEnter {
        metric: LirLayoutMetric,
        rule: LirLayoutRule,
        open_kind: u16,
    },
    /// Return 1 to continue the layout block or 0 to close it with `LayoutExit`.
    LayoutCheck {
        misalign: LirMisalignPolicy,
        close_on_table: Option<u32>,
    },
    // 5. Lookahead and checkpoints
    Peek(PeekQuery),
    Matches(u32),
    Checkpoint,
    /// Commit a consuming, error-free branch. On failure the checkpoint
    /// stays live for Rollback and the next alternative.
    TryCommit {
        checkpoint_local: u16,
    },
    // 6. Recovery queries
    RecoveryContains {
        kind_expr: Box<LirExpr>,
    },
    // Helper call expressions
    CallExpr {
        func_name: String,
        args: Vec<LirExpr>,
    },
}

#[cfg_attr(feature = "parser-cache", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LirStmt {
    // 1. Scalar assignments
    LocalSet(u16, LirExpr),
    // 2. Structured control flow
    Block {
        label: u32,
        body: Vec<LirStmt>,
    },
    Loop {
        label: u32,
        body: Vec<LirStmt>,
    },
    If {
        cond: LirExpr,
        then_body: Vec<LirStmt>,
        else_body: Vec<LirStmt>,
    },
    Switch {
        scrutinee: LirExpr,
        arms: Vec<(u32, Vec<LirStmt>)>,
        default: Vec<LirStmt>,
    },
    Br(u32),
    BrIf {
        label: u32,
        cond: LirExpr,
    },
    Call {
        func_name: String,
        args: Vec<LirExpr>,
    },
    Return(Option<LirExpr>),
    Trap(u32),
    // 4. Contextual lexing and scoped layout actions
    LexModeSet(u16),
    /// Restore the lexer mode saved in a local register by a nested `with-lex-mode`.
    LexModeRestore(u16),
    /// Update the current context flags in `ctx_mask`.
    CtxMaskSet(LirExpr),
    LayoutExit {
        close_kind: u16,
    },
    // 5. Event stream and cover grammar
    Bump {
        expected_kind: Option<u16>,
        required: bool,
    },
    EmitVirtual {
        kind: u16,
        before_trivia: bool,
        threshold_col: u32,
    },
    EmitMissing,
    EmitEmpty,
    StartNode {
        kind: u16,
        is_list: bool,
        ctx_hazard: u8,
    },
    FinishNode,
    Precede {
        marker_local: u16,
        kind: u16,
    },
    Action(lignin_base::peg::Action),
    Rollback {
        checkpoint_local: u16,
    },
    ReshapeEvents {
        start_local: u16,
        op_id: u16,
    },
    // 6. Recovery, diagnostics and boundaries
    RecoveryOp(RecoveryAction),
    BoundaryHook {
        op: BoundaryHookOp,
        rule_id: u16,
    },
    EmitDiag {
        code: u32,
        msg_id: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum LirVerifyError {
    #[error("invalid packed {0} ID or count: {1}")]
    InvalidId(&'static str, usize),
    #[error("invalid PEG instruction or entry at {0}")]
    InvalidPredicate(u32),
    #[error("function `{func}` references out-of-bounds local {index}")]
    InvalidLocal { func: String, index: u16 },
    #[error("function `{func}` references unknown callee `{callee}`")]
    UnknownCallee { func: String, callee: String },
    #[error("function `{func}` references out-of-bounds string id {id}")]
    InvalidStringId { func: String, id: u32 },
    #[error("function `{func}` references out-of-bounds table id {id}")]
    InvalidTableId { func: String, id: u32 },
    #[error("function `{func}` references unknown label {label}")]
    InvalidLabel { func: String, label: u32 },
    #[error("function `{func}` references out-of-bounds lex mode {mode}")]
    InvalidLexMode { func: String, mode: u16 },
    #[error("missing root function `{0}`")]
    MissingRootFunc(String),
    #[error("function `{func}` type mismatch: expected {expected:?}, got {found:?}")]
    TypeMismatch {
        func: String,
        expected: LirType,
        found: LirType,
    },
    #[error(
        "function `{func}` call to `{callee}` arity mismatch: expected {expected}, got {found}"
    )]
    ArityMismatch {
        func: String,
        callee: String,
        expected: usize,
        found: usize,
    },
    #[error("function `{func}` uses void callee `{callee}` in expression position")]
    VoidCalleeInExpr { func: String, callee: String },
}

/// Group identical switch targets in source order. The first occurrence of a key wins.
pub fn group_switch_arms(arms: &[(u32, Vec<LirStmt>)]) -> Vec<(Vec<u32>, &[LirStmt])> {
    let mut groups: Vec<(Vec<u32>, &[LirStmt])> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (key, body) in arms {
        if !seen.insert(*key) {
            continue;
        }
        if let Some((keys, _)) = groups.iter_mut().find(|(_, b)| *b == body.as_slice()) {
            keys.push(*key);
        } else {
            groups.push((vec![*key], body));
        }
    }
    groups
}

/// Checks index bounds, structured control flow and consistent `U32` and `U64` register types.
pub fn assert_lir_well_formed(module: &LirModule) -> Result<(), Vec<LirVerifyError>> {
    let mut errors = Vec::new();
    if module.mode_count as usize >= lignin_base::CHECKPOINT_FIELD_LIMIT {
        errors.push(LirVerifyError::InvalidId(
            "mode",
            module.mode_count as usize,
        ));
    }
    let valid_token = |k: u16| (1..lignin_base::FIRST_RULE_KIND).contains(&k);
    if module.has_lexical_asi && !valid_token(module.asi_token) {
        errors.push(LirVerifyError::InvalidId("ASI", module.asi_token.into()));
    }
    for &kind in &module.asi_triggers {
        if !valid_token(kind) {
            errors.push(LirVerifyError::InvalidId("ASI trigger", kind.into()));
        }
    }
    for &(open, close) in &module.recovery_delimiters {
        for kind in [open, close] {
            if !valid_token(kind) {
                errors.push(LirVerifyError::InvalidId("recovery delimiter", kind.into()));
            }
        }
    }
    for (i, op) in module.predicates.iter().enumerate() {
        if !op.valid(&module.predicates, module.strings.len()) {
            errors.push(LirVerifyError::InvalidPredicate(i as u32));
        }
    }
    let func_sigs: std::collections::BTreeMap<&str, (&[LirType], Option<LirType>)> = module
        .functions
        .iter()
        .map(|f| (f.name.as_str(), (f.params.as_slice(), f.ret)))
        .collect();
    if !func_sigs.contains_key(module.root_func.as_str()) {
        errors.push(LirVerifyError::MissingRootFunc(module.root_func.clone()));
    }
    let max_mode = module.mode_count.max(1);
    for f in &module.functions {
        if f.rule_kind >= lignin_base::FIRST_RESERVED_KIND {
            errors.push(LirVerifyError::InvalidId("rule", f.rule_kind.into()));
        }
        let count = f.params.len() + f.locals.len();
        if count > u16::MAX as usize {
            errors.push(LirVerifyError::InvalidId("local", count));
            continue;
        }
        let mut local_types = Vec::with_capacity(count);
        local_types.extend_from_slice(&f.params);
        local_types.extend_from_slice(&f.locals);
        let mut active_labels = Vec::new();
        for stmt in &f.body {
            verify_stmt(
                module,
                &func_sigs,
                &f.name,
                &local_types,
                f.ret,
                max_mode,
                &mut active_labels,
                stmt,
                &mut errors,
            );
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

#[allow(clippy::too_many_arguments)]
fn verify_stmt(
    module: &LirModule,
    funcs: &std::collections::BTreeMap<&str, (&[LirType], Option<LirType>)>,
    fname: &str,
    local_types: &[LirType],
    fn_ret: Option<LirType>,
    max_mode: u16,
    active_labels: &mut Vec<u32>,
    stmt: &LirStmt,
    errors: &mut Vec<LirVerifyError>,
) {
    let local_limit = local_types.len() as u16;
    match stmt {
        LirStmt::RecoveryOp(RecoveryAction::Push(k))
        | LirStmt::LayoutExit { close_kind: k }
        | LirStmt::EmitVirtual { kind: k, .. }
        | LirStmt::Bump {
            expected_kind: Some(k),
            ..
        } if !(1..lignin_base::FIRST_RULE_KIND).contains(k) => {
            errors.push(LirVerifyError::InvalidId("token", (*k).into()))
        }
        LirStmt::StartNode { kind: 0x0ffe, .. } => {}
        LirStmt::StartNode { kind, .. } | LirStmt::Precede { kind, .. }
            if *kind >= lignin_base::FIRST_RESERVED_KIND =>
        {
            errors.push(LirVerifyError::InvalidId("node", (*kind).into()))
        }
        _ => {}
    }
    match stmt {
        LirStmt::LocalSet(idx, expr) => {
            let expr_ty = verify_expr(module, funcs, fname, local_types, max_mode, expr, errors);
            if let Some(&expected) = local_types.get(*idx as usize) {
                if let Some(found) = expr_ty
                    && found != expected
                {
                    errors.push(LirVerifyError::TypeMismatch {
                        func: fname.to_string(),
                        expected,
                        found,
                    });
                }
            } else {
                errors.push(LirVerifyError::InvalidLocal {
                    func: fname.to_string(),
                    index: *idx,
                });
            }
        }
        LirStmt::Block { label, body } | LirStmt::Loop { label, body } => {
            active_labels.push(*label);
            for s in body {
                verify_stmt(
                    module,
                    funcs,
                    fname,
                    local_types,
                    fn_ret,
                    max_mode,
                    active_labels,
                    s,
                    errors,
                );
            }
            active_labels.pop();
        }
        LirStmt::If {
            cond,
            then_body,
            else_body,
        } => {
            if let Some(cty) =
                verify_expr(module, funcs, fname, local_types, max_mode, cond, errors)
                && cty != LirType::U32
            {
                errors.push(LirVerifyError::TypeMismatch {
                    func: fname.to_string(),
                    expected: LirType::U32,
                    found: cty,
                });
            }
            for s in then_body.iter().chain(else_body.iter()) {
                verify_stmt(
                    module,
                    funcs,
                    fname,
                    local_types,
                    fn_ret,
                    max_mode,
                    active_labels,
                    s,
                    errors,
                );
            }
        }
        LirStmt::Switch {
            scrutinee,
            arms,
            default,
        } => {
            if let Some(sty) = verify_expr(
                module,
                funcs,
                fname,
                local_types,
                max_mode,
                scrutinee,
                errors,
            ) && sty != LirType::U32
            {
                errors.push(LirVerifyError::TypeMismatch {
                    func: fname.to_string(),
                    expected: LirType::U32,
                    found: sty,
                });
            }
            for (_, body) in arms {
                for s in body {
                    verify_stmt(
                        module,
                        funcs,
                        fname,
                        local_types,
                        fn_ret,
                        max_mode,
                        active_labels,
                        s,
                        errors,
                    );
                }
            }
            for s in default {
                verify_stmt(
                    module,
                    funcs,
                    fname,
                    local_types,
                    fn_ret,
                    max_mode,
                    active_labels,
                    s,
                    errors,
                );
            }
        }
        LirStmt::Br(label) => {
            if !active_labels.contains(label) {
                errors.push(LirVerifyError::InvalidLabel {
                    func: fname.to_string(),
                    label: *label,
                });
            }
        }
        LirStmt::BrIf { label, cond } => {
            if !active_labels.contains(label) {
                errors.push(LirVerifyError::InvalidLabel {
                    func: fname.to_string(),
                    label: *label,
                });
            }
            if let Some(cty) =
                verify_expr(module, funcs, fname, local_types, max_mode, cond, errors)
                && cty != LirType::U32
            {
                errors.push(LirVerifyError::TypeMismatch {
                    func: fname.to_string(),
                    expected: LirType::U32,
                    found: cty,
                });
            }
        }
        LirStmt::Call { func_name, args } => {
            if let Some(&(params, _)) = funcs.get(func_name.as_str()) {
                if params.len() != args.len() {
                    errors.push(LirVerifyError::ArityMismatch {
                        func: fname.to_string(),
                        callee: func_name.clone(),
                        expected: params.len(),
                        found: args.len(),
                    });
                }
                for (idx, a) in args.iter().enumerate() {
                    let aty = verify_expr(module, funcs, fname, local_types, max_mode, a, errors);
                    if let (Some(&expected), Some(found)) = (params.get(idx), aty)
                        && found != expected
                    {
                        errors.push(LirVerifyError::TypeMismatch {
                            func: fname.to_string(),
                            expected,
                            found,
                        });
                    }
                }
            } else {
                errors.push(LirVerifyError::UnknownCallee {
                    func: fname.to_string(),
                    callee: func_name.clone(),
                });
                for a in args {
                    verify_expr(module, funcs, fname, local_types, max_mode, a, errors);
                }
            }
        }
        LirStmt::Return(Some(e)) => {
            let rty = verify_expr(module, funcs, fname, local_types, max_mode, e, errors);
            if let (Some(expected), Some(found)) = (fn_ret, rty)
                && found != expected
            {
                errors.push(LirVerifyError::TypeMismatch {
                    func: fname.to_string(),
                    expected,
                    found,
                });
            }
        }
        LirStmt::LexModeSet(mode_id) => {
            if *mode_id >= max_mode {
                errors.push(LirVerifyError::InvalidLexMode {
                    func: fname.to_string(),
                    mode: *mode_id,
                });
            }
        }
        LirStmt::LexModeRestore(local_idx) => {
            if *local_idx >= local_limit {
                errors.push(LirVerifyError::InvalidLocal {
                    func: fname.to_string(),
                    index: *local_idx,
                });
            }
        }
        LirStmt::CtxMaskSet(e) => {
            if let Some(ty) = verify_expr(module, funcs, fname, local_types, max_mode, e, errors)
                && ty != LirType::U32
            {
                errors.push(LirVerifyError::TypeMismatch {
                    func: fname.to_string(),
                    expected: LirType::U32,
                    found: ty,
                });
            }
        }
        LirStmt::Precede { marker_local, .. } => {
            if *marker_local >= local_limit {
                errors.push(LirVerifyError::InvalidLocal {
                    func: fname.to_string(),
                    index: *marker_local,
                });
            }
        }
        LirStmt::Rollback { checkpoint_local } => {
            if *checkpoint_local >= local_limit {
                errors.push(LirVerifyError::InvalidLocal {
                    func: fname.to_string(),
                    index: *checkpoint_local,
                });
            }
        }
        LirStmt::ReshapeEvents { start_local, .. } => {
            if *start_local >= local_limit {
                errors.push(LirVerifyError::InvalidLocal {
                    func: fname.to_string(),
                    index: *start_local,
                });
            }
        }
        LirStmt::EmitDiag { msg_id, .. } => {
            if *msg_id as usize >= module.strings.len() {
                errors.push(LirVerifyError::InvalidStringId {
                    func: fname.to_string(),
                    id: *msg_id,
                });
            }
        }
        _ => {}
    }
}

fn verify_expr(
    module: &LirModule,
    funcs: &std::collections::BTreeMap<&str, (&[LirType], Option<LirType>)>,
    fname: &str,
    local_types: &[LirType],
    max_mode: u16,
    expr: &LirExpr,
    errors: &mut Vec<LirVerifyError>,
) -> Option<LirType> {
    if let LirExpr::LayoutEnter { open_kind, .. } = expr
        && !(1..lignin_base::FIRST_RULE_KIND).contains(open_kind)
    {
        errors.push(LirVerifyError::InvalidId(
            "layout token",
            (*open_kind).into(),
        ));
    }
    match expr {
        LirExpr::Matches(id) => {
            if !matches!(
                module.predicates.get(*id as usize),
                Some(lignin_base::peg::Op::Call(..))
            ) {
                errors.push(LirVerifyError::InvalidPredicate(*id));
            }
            Some(LirType::U32)
        }
        LirExpr::Const32(_) => Some(LirType::U32),
        LirExpr::Const64(_) => Some(LirType::U64),
        LirExpr::TryCommit { checkpoint_local } => {
            if let Some(&ty) = local_types.get(*checkpoint_local as usize) {
                if ty != LirType::U32 {
                    errors.push(LirVerifyError::TypeMismatch {
                        func: fname.to_string(),
                        expected: LirType::U32,
                        found: ty,
                    });
                }
            } else {
                errors.push(LirVerifyError::InvalidLocal {
                    func: fname.to_string(),
                    index: *checkpoint_local,
                });
            }
            Some(LirType::U32)
        }
        LirExpr::LocalGet(idx) => {
            if let Some(&ty) = local_types.get(*idx as usize) {
                Some(ty)
            } else {
                errors.push(LirVerifyError::InvalidLocal {
                    func: fname.to_string(),
                    index: *idx,
                });
                None
            }
        }
        LirExpr::AndThen(a, b) | LirExpr::OrElse(a, b) => {
            for operand in [a, b] {
                if let Some(found) =
                    verify_expr(module, funcs, fname, local_types, max_mode, operand, errors)
                    && found != LirType::U32
                {
                    errors.push(LirVerifyError::TypeMismatch {
                        func: fname.to_string(),
                        expected: LirType::U32,
                        found,
                    });
                }
            }
            Some(LirType::U32)
        }
        LirExpr::Alu(_, a, b) => {
            let ta = verify_expr(module, funcs, fname, local_types, max_mode, a, errors);
            let tb = verify_expr(module, funcs, fname, local_types, max_mode, b, errors);
            if let (Some(la), Some(lb)) = (ta, tb)
                && la != lb
            {
                errors.push(LirVerifyError::TypeMismatch {
                    func: fname.to_string(),
                    expected: la,
                    found: lb,
                });
            }
            ta.or(tb)
        }
        LirExpr::Cmp(_, a, b) => {
            let ta = verify_expr(module, funcs, fname, local_types, max_mode, a, errors);
            let tb = verify_expr(module, funcs, fname, local_types, max_mode, b, errors);
            if let (Some(la), Some(lb)) = (ta, tb)
                && la != lb
            {
                errors.push(LirVerifyError::TypeMismatch {
                    func: fname.to_string(),
                    expected: la,
                    found: lb,
                });
            }
            Some(LirType::U32)
        }
        LirExpr::Widen(a) => {
            if let Some(ta) = verify_expr(module, funcs, fname, local_types, max_mode, a, errors)
                && ta != LirType::U32
            {
                errors.push(LirVerifyError::TypeMismatch {
                    func: fname.to_string(),
                    expected: LirType::U32,
                    found: ta,
                });
            }
            Some(LirType::U64)
        }
        LirExpr::Trunc(a) => {
            if let Some(ta) = verify_expr(module, funcs, fname, local_types, max_mode, a, errors)
                && ta != LirType::U64
            {
                errors.push(LirVerifyError::TypeMismatch {
                    func: fname.to_string(),
                    expected: LirType::U64,
                    found: ta,
                });
            }
            Some(LirType::U32)
        }
        LirExpr::SrcByte(a)
        | LirExpr::Scan { pos: a, .. }
        | LirExpr::RecoveryContains { kind_expr: a } => {
            verify_expr(module, funcs, fname, local_types, max_mode, a, errors);
            Some(LirType::U32)
        }
        LirExpr::SrcSliceEq { offset, str_id } => {
            verify_expr(module, funcs, fname, local_types, max_mode, offset, errors);
            if *str_id as usize >= module.strings.len() {
                errors.push(LirVerifyError::InvalidStringId {
                    func: fname.to_string(),
                    id: *str_id,
                });
            }
            Some(LirType::U32)
        }
        LirExpr::Peek(q) => {
            if let PeekQuery::TextEq { str_id, .. } = q
                && *str_id as usize >= module.strings.len()
            {
                errors.push(LirVerifyError::InvalidStringId {
                    func: fname.to_string(),
                    id: *str_id,
                });
            }
            Some(LirType::U32)
        }
        LirExpr::TableLoad { table_id, index } => {
            if *table_id as usize >= module.tables.len() {
                errors.push(LirVerifyError::InvalidTableId {
                    func: fname.to_string(),
                    id: *table_id,
                });
            }
            verify_expr(module, funcs, fname, local_types, max_mode, index, errors);
            Some(LirType::U32)
        }
        LirExpr::LexModeOp(action) => {
            if let LexModeAction::Set(mode_id) = action
                && *mode_id >= max_mode
            {
                errors.push(LirVerifyError::InvalidLexMode {
                    func: fname.to_string(),
                    mode: *mode_id,
                });
            }
            Some(LirType::U32)
        }
        LirExpr::CtxMaskGet
        | LirExpr::EventMark
        | LirExpr::LayoutEnter { .. }
        | LirExpr::Checkpoint => Some(LirType::U32),
        LirExpr::LayoutCheck {
            close_on_table: Some(tid),
            ..
        } => {
            if *tid as usize >= module.tables.len() {
                errors.push(LirVerifyError::InvalidTableId {
                    func: fname.to_string(),
                    id: *tid,
                });
            }
            Some(LirType::U32)
        }
        LirExpr::LayoutCheck {
            close_on_table: None,
            ..
        } => Some(LirType::U32),
        LirExpr::CallExpr { func_name, args } => {
            if let Some(&(params, ret)) = funcs.get(func_name.as_str()) {
                if params.len() != args.len() {
                    errors.push(LirVerifyError::ArityMismatch {
                        func: fname.to_string(),
                        callee: func_name.clone(),
                        expected: params.len(),
                        found: args.len(),
                    });
                }
                for (idx, a) in args.iter().enumerate() {
                    let aty = verify_expr(module, funcs, fname, local_types, max_mode, a, errors);
                    if let (Some(&expected), Some(found)) = (params.get(idx), aty)
                        && found != expected
                    {
                        errors.push(LirVerifyError::TypeMismatch {
                            func: fname.to_string(),
                            expected,
                            found,
                        });
                    }
                }
                if ret.is_none() {
                    errors.push(LirVerifyError::VoidCalleeInExpr {
                        func: fname.to_string(),
                        callee: func_name.clone(),
                    });
                }
                ret
            } else {
                errors.push(LirVerifyError::UnknownCallee {
                    func: fname.to_string(),
                    callee: func_name.clone(),
                });
                for a in args {
                    verify_expr(module, funcs, fname, local_types, max_mode, a, errors);
                }
                None
            }
        }
    }
}
