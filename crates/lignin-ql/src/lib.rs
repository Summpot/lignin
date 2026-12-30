pub mod engine;
pub mod fact;
pub mod flow;
pub use flow::{is_flow_predicate, project_flow_facts};
pub mod lang;
pub mod resource;
pub mod rewrite;

pub use engine::{
    AggOp, AggregateSpec, Atom, CanonicalKeyFn, CompareOp, Comparison, CoreRule,
    DEFAULT_MAX_FUNCTOR_NEW_TERMS_PER_SCC_EVAL, DEFAULT_MAX_TUPLES_PER_SCC, DatalogEngine,
    DatalogError, EngineDiagnostic, ExternalFunctorFn, FunctorCall, NegatedAtom,
    OVER_DELETE_FALLBACK_RATIO, SccState, SemanticTypeInputs, Term,
};
pub use fact::{
    BoundaryInternTable, CanonicalPredicateSet, DirtySliceBatch, FactProjector, FactRows,
    FactString, FactTuple, FactValue, IncrementalFactSource, ProjectionConfig, RematerializeError,
    RevisionToken, SessionAgnosticFactSink, SessionAgnosticFactSlice, SessionAgnosticRow,
    SessionAgnosticValue, StaticNodeFields, StaticQueryLanguage, TableDrivenFactProjector,
    active_predicate_names, is_cfg_predicate, is_sem_predicate, load_slice_into_engine,
    plan_active_predicates, pred_key, project_cfg_facts, project_sem_facts, trait_pred_name,
};
pub use lang::{
    DiagnosticEmission, LigqProgram, LigqQuery, LigqRewrite, PipelineStep, RewriteActionSpec,
    STDLIB_CLEANUP_UNUSED_IMPORTS_LIGQ, STDLIB_FLOW_TYPE_LIGQ, STDLIB_MAY_LEAK_LIGQ, TemplateSpec,
    parse_ligq, parse_ligq_with_resolver,
};
pub use rewrite::{
    HygieneError, HygieneVerifier, IndentStyle, LayoutIndentFrame, NewlineGuardResult,
    RewriteAction, RewriteContext, RewriteError, RewritePlan, RewriteResult, ShadowSemanticOverlay,
    SlotRewriteMeta, SourceEncodingGuard, build_rewrite_plan_from_engine, check_newline_hazard,
    execute_rewrite_plan, generate_unified_diff, needs_parens, needs_token_separator,
    reindent_snippet, reindent_to_frame, render_native_template, run_rewrite_pipeline,
};
