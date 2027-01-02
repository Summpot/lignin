//! OCaml implementation and interface frontend for Lignin.

#[rustfmt::skip]
pub mod generated;
pub use generated::{ast, sem_tables};

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OcamlLanguage;

impl StaticSyntaxLanguage for OcamlLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::SourceFile;
    const EXTENSIONS: &'static [&'static str] = &["ml", "mli"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for OcamlLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;
    const SCOPE: lignin_sem::ScopeLanguageConfig = lignin_sem::ScopeLanguageConfig {
        language_name: Self::SEM_TABLES.language_name,
        ..lignin_sem::ScopeLanguageConfig::DEFAULT
    };

    fn cfg_kinds() -> lignin_sem::CfgSyntaxKinds {
        use ast::SyntaxKind::*;
        lignin_sem::CfgSyntaxKinds {
            // The CFG builder looks for case clauses among the branch's direct children.
            // Both `match` and `function` keep those clauses in a Cases node.
            branch_kinds: vec![IfExpr as u16, Cases as u16],
            else_token_kinds: vec![KwElse as u16],
            case_kinds: vec![MatchCase as u16],
            except_kinds: vec![MatchCase as u16],
            ..lignin_sem::CfgSyntaxKinds::from_sem_tables(Self::SEM_TABLES)
        }
    }
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for OcamlLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
    const PROJECTION: lignin_ql::ProjectionConfig = lignin_ql::ProjectionConfig {
        list_containers: &[
            "SourceFile",
            "Structure",
            "Signature",
            "ParamList",
            "CallArgs",
        ],
        list_wrappers: &[],
        argument_first: &["Argument"],
        argument_last: &["LabeledArg"],
        resources: None,
        protected_import_tokens: &[],
    };
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for OcamlLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &lignin_db::SingleFileProject;
}

pub fn parse_ocaml(source: &str) -> LigninFileTree {
    OcamlLanguage::parse_file(source, None)
}

pub fn parse_ocaml_root(source: &str) -> Option<ast::SourceFile> {
    OcamlLanguage::parse_root(source)
}
