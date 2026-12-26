//! ParserLir：6 组 27 条结构化指令 + 内部健全性断言（规格 09 §1.2–1.3）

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StackAction {
    Push,
    Pop,
    Top,
    Second,
    SetTop,
    Len,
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
    pub state_slot_count: u16,
    pub stack_count: u16,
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
    // 4. 词法与 filter 状态
    StateGet(u16),
    StackOp { stack_id: u16, op: StackAction, arg: Option<Box<LirExpr>> },
    VisualColsDual { start: Box<LirExpr>, len: Box<LirExpr>, tab_width: u32 },
    // 5. 前瞻
    PeekKind(u8),
    PeekTextEq { lookahead: u8, str_id: u32 },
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
    // 4. 状态修改
    StateSet(u16, LirExpr),
    EmitFilterOut { kind: u16, is_virtual: bool },
    // 5. 事件流与 Cover Grammar
    Bump { expected_kind: Option<u16>, required: bool },
    EmitMissing,
    EmitEmpty,
    StartNode { kind: u16, is_list: bool, ctx_hazard: u8 },
    FinishNode,
    Precede { marker_local: u16, kind: u16 },
    Rollback { checkpoint_local: u16 },
    ReshapeEvents { start_local: u16, op_id: u16 },
    // 6. 恢复、诊断与边界
    RecoveryOp { op: RecoveryAction, arg: Option<LirExpr> },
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
    #[error("function `{func}` references out-of-bounds state slot {slot}")]
    InvalidStateSlot { func: String, slot: u16 },
    #[error("function `{func}` references out-of-bounds stack id {stack}")]
    InvalidStackId { func: String, stack: u16 },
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
    for f in &module.functions {
        let local_limit = (f.params.len() + f.locals.len()) as u16;
        let mut active_labels = Vec::new();
        for stmt in &f.body {
            verify_stmt(
                module,
                &func_names,
                &f.name,
                local_limit,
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
            verify_expr(module, funcs, fname, local_limit, expr, errors);
        }
        LirStmt::Block { label, body } | LirStmt::Loop { label, body } => {
            active_labels.push(*label);
            for s in body {
                verify_stmt(module, funcs, fname, local_limit, active_labels, s, errors);
            }
            active_labels.pop();
        }
        LirStmt::If {
            cond,
            then_body,
            else_body,
        } => {
            verify_expr(module, funcs, fname, local_limit, cond, errors);
            for s in then_body.iter().chain(else_body.iter()) {
                verify_stmt(module, funcs, fname, local_limit, active_labels, s, errors);
            }
        }
        LirStmt::Switch {
            scrutinee,
            arms,
            default,
        } => {
            verify_expr(module, funcs, fname, local_limit, scrutinee, errors);
            for (_, body) in arms {
                for s in body {
                    verify_stmt(module, funcs, fname, local_limit, active_labels, s, errors);
                }
            }
            for s in default {
                verify_stmt(module, funcs, fname, local_limit, active_labels, s, errors);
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
            verify_expr(module, funcs, fname, local_limit, cond, errors);
        }
        LirStmt::Call { func_name, args } => {
            if !funcs.contains(func_name.as_str()) {
                errors.push(LirVerifyError::UnknownCallee {
                    func: fname.to_string(),
                    callee: func_name.clone(),
                });
            }
            for a in args {
                verify_expr(module, funcs, fname, local_limit, a, errors);
            }
        }
        LirStmt::Return(Some(e)) => {
            verify_expr(module, funcs, fname, local_limit, e, errors);
        }
        LirStmt::StateSet(slot, e) => {
            if *slot >= module.state_slot_count {
                errors.push(LirVerifyError::InvalidStateSlot {
                    func: fname.to_string(),
                    slot: *slot,
                });
            }
            verify_expr(module, funcs, fname, local_limit, e, errors);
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
            verify_expr(module, funcs, fname, local_limit, e, errors);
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
            verify_expr(module, funcs, fname, local_limit, a, errors);
            verify_expr(module, funcs, fname, local_limit, b, errors);
        }
        LirExpr::Widen(a)
        | LirExpr::Trunc(a)
        | LirExpr::SrcByte(a)
        | LirExpr::Scan { pos: a, .. }
        | LirExpr::RecoveryContains { kind_expr: a } => {
            verify_expr(module, funcs, fname, local_limit, a, errors);
        }
        LirExpr::SrcSliceEq { offset, str_id } => {
            verify_expr(module, funcs, fname, local_limit, offset, errors);
            if *str_id as usize >= module.strings.len() {
                errors.push(LirVerifyError::InvalidStringId {
                    func: fname.to_string(),
                    id: *str_id,
                });
            }
        }
        LirExpr::PeekTextEq { str_id, .. } => {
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
            verify_expr(module, funcs, fname, local_limit, index, errors);
        }
        LirExpr::StateGet(slot) => {
            if *slot >= module.state_slot_count {
                errors.push(LirVerifyError::InvalidStateSlot {
                    func: fname.to_string(),
                    slot: *slot,
                });
            }
        }
        LirExpr::StackOp { stack_id, arg, .. } => {
            if *stack_id >= module.stack_count {
                errors.push(LirVerifyError::InvalidStackId {
                    func: fname.to_string(),
                    stack: *stack_id,
                });
            }
            if let Some(a) = arg {
                verify_expr(module, funcs, fname, local_limit, a, errors);
            }
        }
        LirExpr::VisualColsDual { start, len, .. } => {
            verify_expr(module, funcs, fname, local_limit, start, errors);
            verify_expr(module, funcs, fname, local_limit, len, errors);
        }
        LirExpr::CallExpr { func_name, args } => {
            if !funcs.contains(func_name.as_str()) {
                errors.push(LirVerifyError::UnknownCallee {
                    func: fname.to_string(),
                    callee: func_name.clone(),
                });
            }
            for a in args {
                verify_expr(module, funcs, fname, local_limit, a, errors);
            }
        }
        _ => {}
    }
}
