//! C# frontend for Lignin.
#![cfg_attr(feature = "ql", doc = include_str!("../README.md"))]

pub mod generated;
pub use generated::{ast, sem_tables};
mod bodies;
pub use bodies::{CsharpBody, CsharpDeclaration, executable_bodies};
mod preprocessor;
pub use preprocessor::{
    CsharpPreprocessor, CsharpSourceParse, CsharpSourceView, parse_csharp_view,
    parse_csharp_written,
};

#[cfg(feature = "sem")]
mod cfg;
#[cfg(feature = "pe")]
pub mod pe;

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

/// The syntax driver always uses the generated grammar, including for incremental
/// parses. Use [`parse_csharp_view`] to opt into split-directive recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CsharpLanguage;

impl StaticSyntaxLanguage for CsharpLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::CompilationUnit;
    const EXTENSIONS: &'static [&'static str] = &["cs", "csx"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for CsharpLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;

    const SCOPE: lignin_sem::ScopeLanguageConfig = lignin_sem::ScopeLanguageConfig {
        language_name: Self::SEM_TABLES.language_name,
        ..lignin_sem::ScopeLanguageConfig::DEFAULT
    };

    fn cfg_kinds() -> lignin_sem::CfgSyntaxKinds {
        lignin_sem::CfgSyntaxKinds {
            lower_body: Some(cfg::lower),
            signatures: Some(cfg::signatures),
            source_index: Some(cfg::source_index),
            ..Default::default()
        }
    }
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for CsharpLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
    const PROJECTION: lignin_ql::ProjectionConfig = lignin_ql::ProjectionConfig {
        list_containers: &["CallArgs", "ParamList", "Block"],
        list_wrappers: &[],
        argument_first: &["Expr", ""],
        argument_last: &["Argument", "RefValue", "OutValue"],
        resources: None,
        protected_import_tokens: &[],
    };
}

/// Raw generated syntax. No configuration is selected to repair split syntax.
pub fn parse_csharp(source: &str) -> LigninFileTree {
    CsharpLanguage::parse_file(source, None)
}

/// The typed root of the raw generated parse.
pub fn parse_csharp_root(source: &str) -> Option<ast::CompilationUnit> {
    CsharpLanguage::parse_root(source)
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for CsharpLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &lignin_db::SingleFileProject;
}
