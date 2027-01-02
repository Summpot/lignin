//! Scala 2 and Scala 3 source files, scripts and sbt build definitions.

#[rustfmt::skip]
pub mod generated;
pub use generated::{ast, sem_tables};

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScalaLanguage;

impl StaticSyntaxLanguage for ScalaLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::SourceFile;
    const EXTENSIONS: &'static [&'static str] = &["scala", "sc", "sbt"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for ScalaLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;
    const SCOPE: lignin_sem::ScopeLanguageConfig = lignin_sem::ScopeLanguageConfig {
        language_name: Self::SEM_TABLES.language_name,
        ignored_binding: Some("_"),
        ..lignin_sem::ScopeLanguageConfig::DEFAULT
    };

    fn cfg_kinds() -> lignin_sem::CfgSyntaxKinds {
        use ast::SyntaxKind::*;
        lignin_sem::CfgSyntaxKinds {
            else_token_kinds: vec![KwElse as u16],
            except_kinds: vec![CatchClause as u16],
            finally_kinds: vec![FinallyClause as u16],
            stmt_kinds: vec![ExprStmt as u16, ValDecl as u16, VarDecl as u16],
            ..lignin_sem::CfgSyntaxKinds::from_sem_tables(Self::SEM_TABLES)
        }
    }
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for ScalaLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
    const PROJECTION: lignin_ql::ProjectionConfig = lignin_ql::ProjectionConfig {
        list_containers: &[
            "ParamList",
            "ParamClause",
            "Arguments",
            "Block",
            "IndentedBlock",
            "CaseBlock",
        ],
        list_wrappers: &["BracedStatements", "InlineStatements"],
        argument_first: &["Expr", ""],
        argument_last: &[],
        resources: None,
        protected_import_tokens: &["_", "*", "given"],
    };
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for ScalaLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &lignin_db::SingleFileProject;
}

pub fn parse_scala(source: &str) -> LigninFileTree {
    ScalaLanguage::parse_file(source, None)
}

pub fn parse_scala_root(source: &str) -> Option<ast::SourceFile> {
    ScalaLanguage::parse_root(source)
}
