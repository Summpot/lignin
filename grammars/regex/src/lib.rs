//! Regex frontend for Lignin.

pub mod generated;
pub use generated::{ast, sem_tables};

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RegexLanguage;

impl StaticSyntaxLanguage for RegexLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::Pattern;
    const EXTENSIONS: &'static [&'static str] = &["regex", "regexp"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for RegexLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;

    const SCOPE: lignin_sem::ScopeLanguageConfig = lignin_sem::ScopeLanguageConfig {
        language_name: Self::SEM_TABLES.language_name,
        ..lignin_sem::ScopeLanguageConfig::DEFAULT
    };
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for RegexLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
}

pub fn parse_regex(source: &str) -> LigninFileTree {
    RegexLanguage::parse_file(source, None)
}

pub fn parse_regex_root(source: &str) -> Option<ast::Pattern> {
    RegexLanguage::parse_root(source)
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for RegexLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &lignin_db::SingleFileProject;
}
