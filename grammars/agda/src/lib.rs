//! Agda frontend for Lignin.

#[rustfmt::skip]
pub mod generated;
pub use generated::{ast, sem_tables};

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AgdaLanguage;

impl StaticSyntaxLanguage for AgdaLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::SourceFile;
    const EXTENSIONS: &'static [&'static str] = &["agda", "lagda"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for AgdaLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;
    const SCOPE: lignin_sem::ScopeLanguageConfig = lignin_sem::ScopeLanguageConfig {
        language_name: Self::SEM_TABLES.language_name,
        ..lignin_sem::ScopeLanguageConfig::DEFAULT
    };
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for AgdaLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
    const PROJECTION: lignin_ql::ProjectionConfig = lignin_ql::ProjectionConfig {
        list_containers: &[
            "ParamList",
            "CallArgs",
            "DeclBlock",
            "IndentedBlock",
            "InlineBlock",
            "BracedBlock",
            "DoBlock",
        ],
        list_wrappers: &[],
        argument_first: &["Atom", "Expr", "ImplicitArg", "InstanceArg", ""],
        argument_last: &["Argument"],
        resources: None,
        // The import node alone cannot account for opened names, aliases,
        // re-exports or uses of a qualified module through its first segment.
        protected_import_tokens: &["open", "public", "as", "."],
    };
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for AgdaLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &lignin_db::SingleFileProject;
}

pub fn parse_agda(source: &str) -> LigninFileTree {
    AgdaLanguage::parse_file(source, None)
}

pub fn parse_agda_root(source: &str) -> Option<ast::SourceFile> {
    AgdaLanguage::parse_root(source)
}
