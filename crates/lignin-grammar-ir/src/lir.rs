//! ParserLir：6 组 27 条结构化指令 + 内部健全性断言（规格 09 §1.2–1.3）
//! 第 4/5/6 组已对齐无状态按需词法 + 解析器驱动上下文（`LexModeOp`、`LayoutEnter`/`LayoutCheck`/`LayoutExit`、
//! `Peek`、`EmitVirtual`、24 B `ParseCheckpoint` 与外层缩进防穿透 `RecoveryOp`）。

use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LirType {
    U32,
    U64,
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// 对应 03 §5.2 的 7 条 SIMD 批量扫描原语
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

/// 第 4 组：`LexModeOp` 动作
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LexModeAction {
    /// 获取当前 `lex_mode`
    Get,
    /// 设置 `lex_mode`（在 `with-lex-mode` 进入/退出时调用）
    Set(u16),
    /// 以 `(src_pos, lex_mode, prev_kind)` 查询键控 4 槽纯函数 `scan_cache`
    ScanCacheLookup,
}

/// 第 4 组：布局度量（镜像 `lignin_std::LayoutMetric`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LirLayoutMetric {
    CpythonDualTab8 = 0,
    Col1 = 1,
    ByteCol = 2,
}

/// 第 4 组：布局规则
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LirLayoutRule {
    StrictGreater = 0,
    AlignFirstToken = 1,
}

/// 第 4 组：错位退缩进策略
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LirMisalignPolicy {
    ConvergeTop = 0,
    ErrorOnly = 1,
}

/// 第 5 组：`Peek` 前瞻查询子类型（`Kind` / `TextEq` / `LayoutFlag`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PeekQuery {
    Kind { lookahead: u8 },
    TextEq { lookahead: u8, str_id: u32 },
    /// 查询 `LayoutFlags`（bit 0: has_preceding_newline, bit 1: is_joint_with_prev, bit 2: is_virtual_asi, bit 3: is_eof）
    LayoutFlag { lookahead: u8, flag_mask: u16 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecoveryAction {
    Push,
    Pop,
    Contains,
    SkipBalanced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoundaryHookOp {
    Enter,
    Exit,
    TrySkipReuse,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LirModule {
    pub language_name: String,
    pub root_func: String,
    pub mode_count: u16,
    pub has_lexical_asi: bool,
    pub asi_token: u16,
    pub asi_triggers: Vec<u16>,
    pub functions: Vec<LirFunction>,
    pub tables: Vec<Vec<u32>>,
    pub strings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LirFunction {
    pub name: String,
    pub rule_kind: u16,
    pub params: Vec<LirType>,
    pub locals: Vec<LirType>,
    pub ret: Option<LirType>,
    pub body: Vec<LirStmt>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LirExpr {
    // 1. 标量运算
    Const32(u32),
    Const64(u64),
    Alu(AluOp, Box<LirExpr>, Box<LirExpr>),
    Cmp(CmpOp, Box<LirExpr>, Box<LirExpr>),
    LocalGet(u16),
    Widen(Box<LirExpr>),
    Trunc(Box<LirExpr>),
    // 3. 只读源码与常量表
    SrcByte(Box<LirExpr>),
    SrcSliceEq { offset: Box<LirExpr>, str_id: u32 },
    TableLoad { table_id: u32, index: Box<LirExpr> },
    Scan { op: SimdScanOp, pos: Box<LirExpr> },
    // 4. 上下文词法与作用域布局查询
    LexModeOp(LexModeAction),
    /// 进入 `(@layout-block)`：返回 1 表示成功压栈并发射 `VirtualAtToken(open_kind)`，0 表示失败/Trap
    LayoutEnter {
        metric: LirLayoutMetric,
        rule: LirLayoutRule,
        open_kind: u16,
    },
    /// 迭代检查 `(@layout-block)`：返回 1 表示继续，0 表示应关闭并执行 `LayoutExit`
    LayoutCheck {
        metric: LirLayoutMetric,
        misalign: LirMisalignPolicy,
        close_on_table: Option<u32>,
    },
    // 5. 前瞻与检查点
    Peek(PeekQuery),
    Checkpoint,
    // 6. 恢复查询
    RecoveryContains { kind_expr: Box<LirExpr> },
    // 辅助调用表达式
    CallExpr { func_name: String, args: Vec<LirExpr> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LirStmt {
    // 1. 标量赋值
    LocalSet(u16, LirExpr),
    // 2. 结构化控制流
    Block { label: u32, body: Vec<LirStmt> },
    Loop { label: u32, body: Vec<LirStmt> },
    If { cond: LirExpr, then_body: Vec<LirStmt>, else_body: Vec<LirStmt> },
    Switch { scrutinee: LirExpr, arms: Vec<(u32, Vec<LirStmt>)>, default: Vec<LirStmt> },
    Br(u32),
    BrIf { label: u32, cond: LirExpr },
    Call { func_name: String, args: Vec<LirExpr> },
    Return(Option<LirExpr>),
    Trap(u32),
    // 4. 上下文词法与作用域布局动作
    LexModeSet(u16),
    LayoutExit { close_kind: u16 },
    // 5. 事件流与 Cover Grammar
    Bump { expected_kind: Option<u16>, required: bool },
    EmitVirtual { kind: u16, before_trivia: bool, threshold_col: u32 },
    EmitMissing,
    EmitEmpty,
    StartNode { kind: u16, is_list: bool, ctx_hazard: u8 },
    FinishNode,
    Precede { marker_local: u16, kind: u16 },
    Rollback { checkpoint_local: u16 },
    ReshapeEvents { start_local: u16, op_id: u16 },
    // 6. 恢复、诊断与边界
    RecoveryOp { op: RecoveryAction, arg: Option<LirExpr>, layout_guard: bool },
    BoundaryHook { op: BoundaryHookOp, rule_id: u16 },
    EmitDiag { code: u32, msg_id: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum LirVerifyError {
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
}

/// 内部 IR 健全性断言（规格 09 §1.3）
pub fn assert_lir_well_formed(module: &LirModule) -> Result<(), Vec<LirVerifyError>> {
    let mut errors = Vec::new();
    let func_names: std::collections::BTreeSet<&str> =
        module.functions.iter().map(|f| f.name.as_str()).collect();
    if !func_names.contains(module.root_func.as_str()) {
        errors.push(LirVerifyError::MissingRootFunc(module.root_func.clone()));
    }
    let max_mode = module.mode_count.max(1);
    for f in &module.functions {
        let local_limit = (f.params.len() + f.locals.len()) as u16;
        let mut active_labels = Vec::new();
        for stmt in &f.body {
            verify_stmt(
                module,
                &func_names,
                &f.name,
                local_limit,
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
    funcs: &std::collections::BTreeSet<&str>,
    fname: &str,
    local_limit: u16,
    max_mode: u16,
    active_labels: &mut Vec<u32>,
    stmt: &LirStmt,
    errors: &mut Vec<LirVerifyError>,
) {
    match stmt {
        LirStmt::LocalSet(idx, expr) => {
            if *idx >= local_limit {
                errors.push(LirVerifyError::InvalidLocal {
                    func: fname.to_string(),
                    index: *idx,
                });
            }
            verify_expr(module, funcs, fname, local_limit, max_mode, expr, errors);
        }
        LirStmt::Block { label, body } | LirStmt::Loop { label, body } => {
            active_labels.push(*label);
            for s in body {
                verify_stmt(module, funcs, fname, local_limit, max_mode, active_labels, s, errors);
            }
            active_labels.pop();
        }
        LirStmt::If {
            cond,
            then_body,
            else_body,
        } => {
            verify_expr(module, funcs, fname, local_limit, max_mode, cond, errors);
            for s in then_body.iter().chain(else_body.iter()) {
                verify_stmt(module, funcs, fname, local_limit, max_mode, active_labels, s, errors);
            }
        }
        LirStmt::Switch {
            scrutinee,
            arms,
            default,
        } => {
            verify_expr(module, funcs, fname, local_limit, max_mode, scrutinee, errors);
            for (_, body) in arms {
                for s in body {
                    verify_stmt(module, funcs, fname, local_limit, max_mode, active_labels, s, errors);
                }
            }
            for s in default {
                verify_stmt(module, funcs, fname, local_limit, max_mode, active_labels, s, errors);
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
            verify_expr(module, funcs, fname, local_limit, max_mode, cond, errors);
        }
        LirStmt::Call { func_name, args } => {
            if !funcs.contains(func_name.as_str()) {
                errors.push(LirVerifyError::UnknownCallee {
                    func: fname.to_string(),
                    callee: func_name.clone(),
                });
            }
            for a in args {
                verify_expr(module, funcs, fname, local_limit, max_mode, a, errors);
            }
        }
        LirStmt::Return(Some(e)) => {
            verify_expr(module, funcs, fname, local_limit, max_mode, e, errors);
        }
        LirStmt::LexModeSet(mode_id) => {
            if *mode_id >= max_mode {
                errors.push(LirVerifyError::InvalidLexMode {
                    func: fname.to_string(),
                    mode: *mode_id,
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
        LirStmt::RecoveryOp { arg: Some(e), .. } => {
            verify_expr(module, funcs, fname, local_limit, max_mode, e, errors);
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
    funcs: &std::collections::BTreeSet<&str>,
    fname: &str,
    local_limit: u16,
    max_mode: u16,
    expr: &LirExpr,
    errors: &mut Vec<LirVerifyError>,
) {
    match expr {
        LirExpr::LocalGet(idx) => {
            if *idx >= local_limit {
                errors.push(LirVerifyError::InvalidLocal {
                    func: fname.to_string(),
                    index: *idx,
                });
            }
        }
        LirExpr::Alu(_, a, b) | LirExpr::Cmp(_, a, b) => {
            verify_expr(module, funcs, fname, local_limit, max_mode, a, errors);
            verify_expr(module, funcs, fname, local_limit, max_mode, b, errors);
        }
        LirExpr::Widen(a)
        | LirExpr::Trunc(a)
        | LirExpr::SrcByte(a)
        | LirExpr::Scan { pos: a, .. }
        | LirExpr::RecoveryContains { kind_expr: a } => {
            verify_expr(module, funcs, fname, local_limit, max_mode, a, errors);
        }
        LirExpr::SrcSliceEq { offset, str_id } => {
            verify_expr(module, funcs, fname, local_limit, max_mode, offset, errors);
            if *str_id as usize >= module.strings.len() {
                errors.push(LirVerifyError::InvalidStringId {
                    func: fname.to_string(),
                    id: *str_id,
                });
            }
        }
        LirExpr::Peek(PeekQuery::TextEq { str_id, .. }) => {
            if *str_id as usize >= module.strings.len() {
                errors.push(LirVerifyError::InvalidStringId {
                    func: fname.to_string(),
                    id: *str_id,
                });
            }
        }
        LirExpr::TableLoad { table_id, index } => {
            if *table_id as usize >= module.tables.len() {
                errors.push(LirVerifyError::InvalidTableId {
                    func: fname.to_string(),
                    id: *table_id,
                });
            }
            verify_expr(module, funcs, fname, local_limit, max_mode, index, errors);
        }
        LirExpr::LexModeOp(LexModeAction::Set(mode_id)) => {
            if *mode_id >= max_mode {
                errors.push(LirVerifyError::InvalidLexMode {
                    func: fname.to_string(),
                    mode: *mode_id,
                });
            }
        }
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
        }
        LirExpr::CallExpr { func_name, args } => {
            if !funcs.contains(func_name.as_str()) {
                errors.push(LirVerifyError::UnknownCallee {
                    func: fname.to_string(),
                    callee: func_name.clone(),
                });
            }
            for a in args {
                verify_expr(module, funcs, fname, local_limit, max_mode, a, errors);
            }
        }
        _ => {}
    }
}
