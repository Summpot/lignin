//! Verilog / SystemVerilog frontend for Lignin.

#[rustfmt::skip]
pub mod generated;
pub use generated::{ast, sem_tables};

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VerilogLanguage;

impl StaticSyntaxLanguage for VerilogLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::SourceFile;
    const EXTENSIONS: &'static [&'static str] = &["v", "vh", "sv", "svh"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for VerilogLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;

    const SCOPE: lignin_sem::ScopeLanguageConfig = lignin_sem::ScopeLanguageConfig {
        language_name: Self::SEM_TABLES.language_name,
        ..lignin_sem::ScopeLanguageConfig::DEFAULT
    };

    fn cfg_kinds() -> lignin_sem::CfgSyntaxKinds {
        use ast::SyntaxKind::*;
        lignin_sem::CfgSyntaxKinds {
            case_kinds: vec![CaseItem as u16],
            else_token_kinds: vec![KwElse as u16],
            default_token_kinds: vec![KwDefault as u16],
            break_token_kinds: vec![KwBreak as u16],
            continue_token_kinds: vec![KwContinue as u16],
            stmt_kinds: vec![
                ExprStmt as u16,
                VarDecl as u16,
                CallExpr as u16,
                ContinuousAssign as u16,
                AssertionStmt as u16,
                EventTrigger as u16,
            ],
            ..lignin_sem::CfgSyntaxKinds::from_sem_tables(Self::SEM_TABLES)
        }
    }
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for VerilogLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
    const PROJECTION: lignin_ql::ProjectionConfig = lignin_ql::ProjectionConfig {
        list_containers: &[
            "CallArgs",
            "ParamList",
            "PortList",
            "ParameterPortList",
            "FunctionBody",
            "TaskBody",
            "Block",
            "ForkStmt",
        ],
        list_wrappers: &[],
        argument_first: &["Expr", ""],
        argument_last: &[],
        resources: None,
        protected_import_tokens: &[],
    };
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for VerilogLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &lignin_db::SingleFileProject;
}

/// Parse the original source, retaining directives, trivia and recovery nodes.
pub fn parse_verilog(source: &str) -> LigninFileTree {
    VerilogLanguage::parse_file(source, None)
}

/// Return the typed source file, including any recovered syntax.
pub fn parse_verilog_root(source: &str) -> Option<ast::SourceFile> {
    VerilogLanguage::parse_root(source)
}
