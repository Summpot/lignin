pub mod cfg;
pub mod driver;
pub mod flow;
pub mod hooks;
pub mod scope;
pub mod ssa;
pub mod types;

pub use cfg::{
    ArgumentMode, Binary, BodyCfg, BodyInfo, BodyLowering, CallArgument, Capture, CaptureRoot,
    CfgArgument, CfgBranchEdge, CfgBranchKind, CfgBuilder, CfgContext, CfgEdge, CfgEdgeKind,
    CfgInstruction, CfgNodeId, CfgNodeRole, CfgPlace, CfgRoutes, CfgScope, CfgSyntaxKinds,
    CfgTarget, Closure, Constant, Destination, EulerInterval, Instruction, Opcode, Operand, Unary,
};
pub use driver::{
    Assignment, AssignmentBinding, AssignmentSite, ImportSite, NarrowingGuard, ParsedImport,
    SemanticBuildCtx, SemanticDriver, StaticSemanticLanguage, TableDrivenSemanticDriver,
};
pub use hooks::{
    ExpansionEntry, ExpansionMap, HookControl, HookResolution, LocalSemanticView,
    MacroExpansionHook, MacroExpansionOutput, MemberResolutionHook, PreprocessSourceHook,
    PreprocessedSource, TypeReductionContext, TypeReductionHook,
};
pub use scope::{
    BodyScopeGraph, BoundaryInterfaceSummary, BuiltinScope, BuiltinTypeKind, Decl, DeclMeta,
    EdgeLabel, EntityKind, ModuleInterfaceGraph, Namespace, RawModuleInterface, Ref, Resolution,
    ResolvedBody, ScopeEdge, ScopeGraph, ScopeLanguageConfig, ScopeTag, UnresolvedAttrContribution,
    UnresolvedTypeHint, Visibility,
};
pub use types::{
    EffectiveTypeMember, FunctorBudget, MAX_FUNCTOR_NEW_TERMS_PER_SCC_EVAL, MAX_FUNCTOR_TYPE_DEPTH,
    MAX_TYPE_TERM_DEPTH, MAX_TYPE_TERM_NODES, MAX_UNION_ARITY, NarrowingScopeTracker, TypeInterner,
    TypeTerm, WrapperKind, build_effective_type_members, resolve_member_access,
    resolve_member_access_in_scope, subst_call_return_type, subst_member_type,
};
