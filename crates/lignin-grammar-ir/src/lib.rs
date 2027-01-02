pub mod compiled;
pub mod decode;
pub mod lir;
#[cfg(feature = "runtime-tables")]
pub mod runtime;
pub mod sexpr;
pub mod surface;

pub use compiled::{
    CompiledAsi, CompiledBranch, CompiledCtxParam, CompiledDelimited, CompiledDfa,
    CompiledGrammarIr, CompiledLayoutBlock, CompiledMode, CompiledNodeField, CompiledNodeSchema,
    CompiledPrattPrec, CompiledPredicates, CompiledRule, CompiledRuleBody, CompiledRuleKind,
    CompiledScopeAction, CompiledScopeRule, CompiledSemTables, CompiledSeqItem, CompiledToken,
    CompiledTraitImpl, CompiledTypingAction, CompiledTypingRule, CompiledValidateLhs,
    FieldCardinality, PrattFixity,
};
pub use decode::decode_grammar;
pub use lignin_std::highlight::{HighlightKind, HighlightRule, HighlightStep};
pub use lir::{
    AluOp, BoundaryHookOp, CmpOp, LexModeAction, LirExpr, LirFunction, LirLayoutMetric,
    LirLayoutRule, LirMisalignPolicy, LirModule, LirStmt, LirType, LirVerifyError, PeekQuery,
    RecoveryAction, SimdScanOp, assert_lir_well_formed,
};
pub use sexpr::{DecodeError, SExprView};
pub use surface::*;

/// Standard modules of the grammar language, available during bootstrap.
pub const LIG_STD_MODULES: &[(&str, &str)] = &[
    (
        "std/traits",
        include_str!("../../../grammars/lig/std/traits.lig"),
    ),
    (
        "std/layout",
        include_str!("../../../grammars/lig/std/layout.lig"),
    ),
];
