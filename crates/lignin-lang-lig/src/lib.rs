//! L3 `.lig` 自举语言前端包（纯 Rust 签入 src/generated/，零 build.rs，无循环依赖）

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

    fn language_id() -> LanguageId {
        LanguageId(0)
    }

    fn grammar_digest() -> Digest32 {
        let h = blake3::hash(generated::parser_lir::GRAMMAR_HASH_HEX.as_bytes());
        Digest32(*h.as_bytes())
    }

    fn encode_boundary_state(state: &Self::BoundaryState) -> EncodedBoundaryState {
        state.encode()
    }

    fn decode_boundary_state(raw: &EncodedBoundaryState) -> Self::BoundaryState {
        ParseBoundaryState::decode(raw)
    }

    fn parse_file(source: &str, _reuse: Option<&BoundaryReuseCtx<Self>>) -> LigninFileTree {
        generated::parser_lir::parse_file(source)
    }

    fn parse_boundary(
        rule_id: RuleId,
        slice: &str,
        entry_state: &Self::BoundaryState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<Self::BoundaryState> {
        let (tree, exit_state, popped_col) =
            generated::parser_lir::parse_boundary(rule_id, slice, entry_state, termination);
        BoundaryParseOutput {
            subtree: tree.live_root,
            ast_ids: tree.skeleton_ast_ids,
            new_end: lignin_base::TextSize(slice.len() as u32),
            exit_state,
            termination,
            popped_col,
            has_self_attr_write: false,
            local_imports: Box::new([]),
            diagnostics: tree.diagnostics.iter().cloned().collect(),
            boundary_id: lignin_base::BoundaryId::ROOT,
            rule_id,
        }
    }

    fn parse_template_fragment(
        _rule_id: RuleId,
        snippet: &str,
        _sigil: TemplateSigil,
    ) -> Result<TemplateGreenArena, TemplateError> {
        let tree = generated::parser_lir::parse_file(snippet);
        Ok(TemplateGreenArena {
            root: tree.live_root,
            meta_var_slots: Box::new([]),
        })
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
}

pub fn parse_lig(source: &str) -> LigninFileTree {
    generated::parser_lir::parse_file(source)
}

pub fn parse_lig_root(source: &str) -> Option<ast::SourceFile> {
    let tree = parse_lig(source);
    let root = lignin_syntax::SyntaxNode::new_root(tree.live_root);
    ast::SourceFile::cast(root)
}
