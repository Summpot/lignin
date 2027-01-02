//! Layer 3 frontend for the `.lig` bootstrap language. Checking the generated Rust sources into
//! `src/generated/` keeps the grammar compiler out of the build dependency graph.

#[cfg(feature = "workspace")]
pub mod project;

pub mod generated;
pub use generated::{ast, sem_tables};

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LigLanguage;

impl StaticSyntaxLanguage for LigLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::SourceFile;
    const EXTENSIONS: &'static [&'static str] = &["lig"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for LigLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;

    const SCOPE: lignin_sem::ScopeLanguageConfig = lignin_sem::ScopeLanguageConfig {
        language_name: Self::SEM_TABLES.language_name,
        ..lignin_sem::ScopeLanguageConfig::DEFAULT
    };
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for LigLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
}

pub fn parse_lig(source: &str) -> LigninFileTree {
    LigLanguage::parse_file(source, None)
}

pub fn parse_lig_root(source: &str) -> Option<ast::SourceFile> {
    LigLanguage::parse_root(source)
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for LigLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &Self;
}
