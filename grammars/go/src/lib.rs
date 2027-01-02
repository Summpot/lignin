//! Layer 3 Go frontend. The generated Rust sources in `src/generated/` let this crate build
//! without a build script or a dependency on the grammar compiler.

#[cfg(feature = "workspace")]
pub mod project;
#[cfg(feature = "workspace")]
mod signature;
#[cfg(feature = "workspace")]
mod typing;

mod bodies;
pub use bodies::{GoBody, GoDeclaration, executable_bodies};
pub mod generated;
pub use generated::{ast, sem_tables};
#[cfg(feature = "sem")]
mod cfg;
#[cfg(feature = "ql")]
mod query;
#[cfg(feature = "sem")]
mod semantic;

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GoLanguage;

impl StaticSyntaxLanguage for GoLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::SourceFile;
    const EXTENSIONS: &'static [&'static str] = &["go"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
    const INTERFACE: Option<lignin_syntax::BoundaryTermination> =
        Some(lignin_syntax::BoundaryTermination::ExplicitDelimiter);
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for GoLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;

    fn cfg_kinds() -> lignin_sem::CfgSyntaxKinds {
        cfg::cfg_kinds()
    }

    const SCOPE: lignin_sem::ScopeLanguageConfig = semantic::SCOPE;
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for GoLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
    const PROJECTION: lignin_ql::ProjectionConfig = lignin_ql::ProjectionConfig {
        list_containers: &[
            "CallArgs",
            "ParamList",
            "NamedParamList",
            "UnnamedTypeParamList",
            "Block",
        ],
        argument_first: &["CallArg", "TypeOrExpr", "NormalExpr", "Expr", ""],
        argument_last: &[],
        list_wrappers: &["ArgList"],
        resources: Some(query::resources),
        protected_import_tokens: &[".", "_", "\"C\"", "`C`"],
    };
}

pub fn parse_go(source: &str) -> LigninFileTree {
    GoLanguage::parse_file(source, None)
}

pub fn parse_go_root(source: &str) -> Option<ast::SourceFile> {
    GoLanguage::parse_root(source)
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for GoLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &Self;
    const TYPING: Option<&'static dyn lignin_db::typing::TypeLanguage> = Some(&Self);
}
