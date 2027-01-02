//! C frontend for Lignin.

pub mod generated;
pub use generated::{ast, sem_tables};
mod bodies;
mod declaration;
pub use bodies::{Body as CBody, executable_bodies};
pub use declaration::Declaration as CDeclaration;
#[cfg(feature = "sem")]
mod cfg;
#[cfg(feature = "sem")]
use CLanguage as Language;
#[cfg(feature = "sem")]
impl cfg::Dialect for CLanguage {}

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CLanguage;

impl StaticSyntaxLanguage for CLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::TranslationUnit;
    const EXTENSIONS: &'static [&'static str] = &["c", "h"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for CLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;

    const SCOPE: lignin_sem::ScopeLanguageConfig = lignin_sem::ScopeLanguageConfig {
        language_name: Self::SEM_TABLES.language_name,
        ..lignin_sem::ScopeLanguageConfig::DEFAULT
    };

    fn cfg_kinds() -> lignin_sem::CfgSyntaxKinds {
        use ast::SyntaxKind::*;
        lignin_sem::CfgSyntaxKinds {
            lower_body: Some(cfg::lower),
            signatures: Some(cfg::signatures),
            source_index: Some(cfg::source_index),
            case_kinds: vec![CaseClause as u16],
            else_token_kinds: vec![KwElse as u16],
            default_token_kinds: vec![KwDefault as u16],
            break_token_kinds: vec![KwBreak as u16],
            continue_token_kinds: vec![KwContinue as u16],
            stmt_kinds: vec![ExprStmt as u16, VarDecl as u16, CallExpr as u16],
            ..lignin_sem::CfgSyntaxKinds::from_sem_tables(Self::SEM_TABLES)
        }
    }
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for CLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
    const PROJECTION: lignin_ql::ProjectionConfig = lignin_ql::ProjectionConfig {
        list_containers: &["CallArgs", "ParamList", "Block"],
        list_wrappers: &[],
        argument_first: &["Expr", ""],
        argument_last: &[],
        resources: None,
        protected_import_tokens: &[],
    };
}

pub fn parse_c(source: &str) -> LigninFileTree {
    CLanguage::parse_file(source, None)
}

/// Parse declarations and statements in every branch, including literal `#if 0`.
/// Disabled text that is not valid C can produce diagnostics in this view.
pub fn parse_c_written(source: &str) -> LigninFileTree {
    generated::parser_lir::parse_with_context(source, source, [true])
}

pub fn parse_c_root(source: &str) -> Option<ast::TranslationUnit> {
    CLanguage::parse_root(source)
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for CLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &lignin_db::SingleFileProject;
}
