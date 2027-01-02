//! TypeScript frontend for Lignin.

#[path = "../../javascript/src/bodies.rs"]
mod bodies;
#[cfg(feature = "sem")]
#[path = "../../javascript/src/cfg/mod.rs"]
mod cfg;
#[cfg(feature = "workspace")]
use TypescriptLanguage as Language;
pub use bodies::{Body as TypescriptBody, Declaration as TypescriptDeclaration, executable_bodies};
#[cfg(feature = "workspace")]
#[path = "../../javascript/src/project.rs"]
mod project;
#[cfg(feature = "sem")]
#[path = "../../javascript/src/semantic.rs"]
mod semantic;
#[cfg(feature = "workspace")]
#[path = "../../javascript/src/typing.rs"]
mod typing;

pub mod generated;
pub use generated::{ast, sem_tables};

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TypescriptLanguage;

impl StaticSyntaxLanguage for TypescriptLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::Program;
    const EXTENSIONS: &'static [&'static str] = &["ts", "mts", "cts"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for TypescriptLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;

    const SCOPE: lignin_sem::ScopeLanguageConfig = semantic::SCOPE;

    fn cfg_kinds() -> lignin_sem::CfgSyntaxKinds {
        semantic::cfg_kinds()
    }
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for TypescriptLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
    const PROJECTION: lignin_ql::ProjectionConfig = lignin_ql::ProjectionConfig {
        list_containers: &["CallArgs", "ParamList", "Block"],
        list_wrappers: &[],
        argument_first: &["Expr", ""],
        argument_last: &[],
        resources: None,
        protected_import_tokens: &["*"],
    };
}

pub fn parse_typescript(source: &str) -> LigninFileTree {
    TypescriptLanguage::parse_file(source, None)
}

pub fn parse_typescript_root(source: &str) -> Option<ast::Program> {
    TypescriptLanguage::parse_root(source)
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for TypescriptLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &Self;
    const TYPING: Option<&'static dyn lignin_db::typing::TypeLanguage> = Some(&Self);
}
