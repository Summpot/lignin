//! Layer 3 Python 3 frontend. The generated Rust sources in `src/generated/` let this crate build
//! without a build script or a dependency on the grammar compiler.

#[cfg(feature = "workspace")]
pub mod project;
#[cfg(feature = "workspace")]
mod signature;
#[cfg(feature = "workspace")]
mod typing;

pub mod generated;
pub use generated::{ast, sem_tables};
mod bodies;
pub use bodies::{PythonBody, PythonDeclaration, executable_bodies};
pub mod typeshed;
pub use typeshed::embedded_typeshed_stubs;
#[cfg(feature = "sem")]
mod cfg;
#[cfg(feature = "ql")]
mod query;
#[cfg(feature = "sem")]
mod semantic;

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PythonLanguage;

impl StaticSyntaxLanguage for PythonLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::Module;
    const EXTENSIONS: &'static [&'static str] = &["py", "pyi"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
    const INTERFACE: Option<lignin_syntax::BoundaryTermination> =
        Some(lignin_syntax::BoundaryTermination::LayoutDedent { body_min_col: 0 });
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for PythonLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;

    fn cfg_kinds() -> lignin_sem::CfgSyntaxKinds {
        lignin_sem::CfgSyntaxKinds {
            lower_body: Some(cfg::lower),
            signatures: Some(cfg::signatures),
            source_index: Some(cfg::source_index),
            ..cfg::cfg_kinds()
        }
    }

    const SCOPE: lignin_sem::ScopeLanguageConfig = semantic::SCOPE;
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for PythonLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
    const PROJECTION: lignin_ql::ProjectionConfig = lignin_ql::ProjectionConfig {
        list_containers: &[
            "CallArgs",
            "ArgList",
            "ParamList",
            "BlockSuite",
            "SingleLineSuite",
        ],
        argument_first: &["Expr", ""],
        argument_last: &["ArgItem"],
        list_wrappers: &["ArgList"],
        resources: Some(query::resources),
        protected_import_tokens: &[],
    };
}

pub fn parse_python(source: &str) -> LigninFileTree {
    PythonLanguage::parse_file(source, None)
}

pub fn parse_python_root(source: &str) -> Option<ast::Module> {
    PythonLanguage::parse_root(source)
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for PythonLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &Self;
    const TYPING: Option<&'static dyn lignin_db::typing::TypeLanguage> = Some(&Self);
}
