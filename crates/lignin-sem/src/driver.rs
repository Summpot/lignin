//! L2 语义驱动 Trait 与只读构建上下文（规格 07 §2.1）

use std::sync::Arc;

use lignin_base::{BoundaryId, ConcurrentInterner, FileId};
use lignin_std::{StaticSemFactTables, StaticSyntaxLanguage};
use lignin_syntax::{GreenSubtree, LocalAstIdMap};

use crate::scope::{
    BodyScopeGraph, BoundaryInterfaceSummary, RawModuleInterface, ScopeLanguageConfig,
};

pub struct SemanticBuildCtx<'a> {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    pub ast_ids: &'a LocalAstIdMap,
    pub interner: &'a ConcurrentInterner,
}

pub trait StaticSemanticLanguage: StaticSyntaxLanguage {
    fn sem_fact_tables() -> &'static StaticSemFactTables;
    fn scope_config() -> &'static ScopeLanguageConfig;
}

pub trait SemanticDriver: Send + Sync + 'static {
    fn extract_module_interface(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        erased_skeleton: &GreenSubtree,
    ) -> RawModuleInterface;
    fn extract_boundary_summary(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        boundary: &GreenSubtree,
    ) -> Option<BoundaryInterfaceSummary>;
    fn build_body_scope_graph(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        boundary: &GreenSubtree,
    ) -> BodyScopeGraph;
    fn scope_config(&self) -> &ScopeLanguageConfig;
}

/// 统一数据驱动适配器：消费静态或动态 Arc<StaticSemFactTables>，零 FFI 往返
pub struct TableDrivenSemanticDriver {
    pub tables: Arc<StaticSemFactTables>,
    pub scope_config: ScopeLanguageConfig,
}

impl TableDrivenSemanticDriver {
    pub fn new(tables: StaticSemFactTables, scope_config: ScopeLanguageConfig) -> Self {
        Self {
            tables: Arc::new(tables),
            scope_config,
        }
    }
}

impl SemanticDriver for TableDrivenSemanticDriver {
    fn extract_module_interface(
        &self,
        _ctx: &SemanticBuildCtx<'_>,
        _erased_skeleton: &GreenSubtree,
    ) -> RawModuleInterface {
        RawModuleInterface::default()
    }

    fn extract_boundary_summary(
        &self,
        _ctx: &SemanticBuildCtx<'_>,
        _boundary: &GreenSubtree,
    ) -> Option<BoundaryInterfaceSummary> {
        None
    }

    fn build_body_scope_graph(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        _boundary: &GreenSubtree,
    ) -> BodyScopeGraph {
        let mut graph = crate::scope::ScopeGraph::new();
        let entry_port = graph.new_scope();
        BodyScopeGraph {
            boundary_id: ctx.boundary_id,
            entry_port,
            graph,
            stub_entry_scopes: Default::default(),
        }
    }

    fn scope_config(&self) -> &ScopeLanguageConfig {
        &self.scope_config
    }
}
