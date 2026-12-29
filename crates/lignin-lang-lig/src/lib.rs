//! Layer 3 frontend for the `.lig` bootstrap language. Checking the generated Rust sources into
//! `src/generated/` keeps the grammar compiler out of the build dependency graph.

pub mod generated;

use lignin_base::{Digest32, EncodedBoundaryState, LanguageId, RuleId};
use lignin_std::{
    AstNode, BoundaryParseOutput, BoundaryReuseCtx, StaticSyntaxLanguage, TemplateError,
    TemplateGreenArena, TemplateSigil,
};
use lignin_syntax::{BoundaryTermination, LigninFileTree, ParseBoundaryState};

pub use generated::ast;
pub use generated::sem_tables;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LigLanguage;

impl StaticSyntaxLanguage for LigLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type BoundaryState = ParseBoundaryState;
    type RootNode = ast::SourceFile;

    fn rewrite_syntax() -> lignin_std::driver::RewriteSyntax<'static> {
        ast::REWRITE_SYNTAX
    }
    fn raw_first_len(source: &str) -> usize {
        generated::parser_lir::raw_first_len(source)
    }
    fn language_id() -> LanguageId {
        LanguageId(0)
    }

    fn grammar_digest() -> Digest32 {
        generated::parser_lir::GRAMMAR_DIGEST
    }

    fn encode_boundary_state(state: &Self::BoundaryState) -> EncodedBoundaryState {
        state.encode()
    }

    fn decode_boundary_state(raw: &EncodedBoundaryState) -> Self::BoundaryState {
        ParseBoundaryState::decode(raw)
    }

    fn parse_file(source: &str, reuse: Option<&BoundaryReuseCtx<Self>>) -> LigninFileTree {
        if let Some(r) = reuse {
            return generated::parser_lir::parse_file_with_reuse(
                source,
                &r.prev_tree.boundaries,
                r.edit_old_end,
                r.delta,
            );
        }
        generated::parser_lir::parse_file(source)
    }

    fn parse_boundary(
        rule_id: RuleId,
        slice: &str,
        entry_state: &Self::BoundaryState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<Self::BoundaryState> {
        let (
            tree,
            new_end,
            exit_state,
            actual_term,
            popped_col,
            has_self_attr_write,
            local_imports,
        ) = generated::parser_lir::parse_boundary(rule_id, slice, entry_state, termination);
        BoundaryParseOutput {
            subtree: tree.live_root,
            ast_ids: tree.skeleton_ast_ids,
            new_end,
            exit_state,
            termination: actual_term,
            popped_col,
            has_self_attr_write,
            local_imports,
            diagnostics: tree.diagnostics.iter().cloned().collect(),
            boundary_id: lignin_base::BoundaryId::ROOT,
            rule_id,
        }
    }

    fn parse_template_fragment(
        rule_id: RuleId,
        snippet: &str,
        sigil: Option<&TemplateSigil>,
    ) -> Result<TemplateGreenArena, TemplateError> {
        generated::parser_lir::parse_template_fragment(rule_id, snippet, sigil)
    }
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for LigLanguage {
    fn sem_fact_tables() -> &'static lignin_std::StaticSemFactTables {
        &sem_tables::SEM_FACT_TABLES
    }

    fn scope_config() -> &'static lignin_sem::ScopeLanguageConfig {
        static CFG: std::sync::OnceLock<lignin_sem::ScopeLanguageConfig> =
            std::sync::OnceLock::new();
        CFG.get_or_init(lignin_sem::ScopeLanguageConfig::lig)
    }
}

#[cfg(feature = "ql")]
pub fn fact_projector() -> lignin_ql::TableDrivenFactProjector {
    lignin_ql::TableDrivenFactProjector::new(
        std::sync::Arc::new(sem_tables::SEM_FACT_TABLES),
        Some(ast::static_token_text),
    )
    .with_schema(ast::NODE_FIELDS)
}

pub fn parse_lig(source: &str) -> LigninFileTree {
    generated::parser_lir::parse_file(source)
}

pub fn parse_lig_root(source: &str) -> Option<ast::SourceFile> {
    let tree = parse_lig(source);
    let root = lignin_syntax::SyntaxNode::new_root(tree.live_root);
    ast::SourceFile::cast(root)
}
