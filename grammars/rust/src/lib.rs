//! Rust frontend for Lignin.

mod bodies;
pub use bodies::{RustBody, RustDeclaration, executable_bodies};
#[cfg(feature = "sem")]
mod cfg;
#[cfg(feature = "workspace")]
mod project;
#[cfg(feature = "sem")]
mod semantic;
#[cfg(feature = "workspace")]
mod typing;

pub mod generated;
pub use generated::{ast, sem_tables};

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RustLanguage;

impl StaticSyntaxLanguage for RustLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::SourceFile;
    const INTERFACE: Option<lignin_syntax::BoundaryTermination> =
        Some(lignin_syntax::BoundaryTermination::ExplicitDelimiter);
    const EXTENSIONS: &'static [&'static str] = &["rs"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for RustLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;

    const SCOPE: lignin_sem::ScopeLanguageConfig = semantic::SCOPE;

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
impl lignin_ql::StaticQueryLanguage for RustLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
    const PROJECTION: lignin_ql::ProjectionConfig = lignin_ql::ProjectionConfig {
        list_containers: &[
            "CallArgs",
            "ParamList",
            "Block",
            "GenericParams",
            "TypeArgs",
        ],
        list_wrappers: &[],
        argument_first: &["Expr", ""],
        argument_last: &["Argument", "Param"],
        resources: None,
        protected_import_tokens: &["*"],
    };
}

pub fn parse_rust(source: &str) -> LigninFileTree {
    RustLanguage::parse_file(source, None)
}

pub fn parse_rust_root(source: &str) -> Option<ast::SourceFile> {
    RustLanguage::parse_root(source)
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for RustLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &Self;
    const TYPING: Option<&'static dyn lignin_db::typing::TypeLanguage> = Some(&Self);
}
