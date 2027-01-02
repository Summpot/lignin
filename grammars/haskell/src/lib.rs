//! Haskell frontend for Lignin.

#[rustfmt::skip]
pub mod generated;
pub use generated::{ast, sem_tables};

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HaskellLanguage;

impl StaticSyntaxLanguage for HaskellLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::SourceFile;
    const EXTENSIONS: &'static [&'static str] = &["hs", "hs-boot", "hsc"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for HaskellLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;

    const SCOPE: lignin_sem::ScopeLanguageConfig = lignin_sem::ScopeLanguageConfig {
        language_name: Self::SEM_TABLES.language_name,
        // Use the same identifier rules for bind statements as for patterns, including primes.
        is_identifier: |name| {
            let tokens = (Self::PARSER.raw_tokens)(name);
            matches!(tokens.as_slice(), [t] if t.kind == ast::SyntaxKind::IDENT as u16)
        },
        ..lignin_sem::ScopeLanguageConfig::DEFAULT
    };

    fn cfg_kinds() -> lignin_sem::CfgSyntaxKinds {
        use ast::SyntaxKind::*;
        let mut kinds = lignin_sem::CfgSyntaxKinds::from_sem_tables(Self::SEM_TABLES);
        // The CFG builder looks for alternatives directly under the branch's list.
        kinds
            .branch_kinds
            .retain(|&k| k != CaseExpr as u16 && k != LambdaCaseExpr as u16);
        kinds.branch_kinds.extend([
            AlternativeLines as u16,
            BracedAlternatives as u16,
            InlineAlternatives as u16,
            GuardedEquations as u16,
            GuardedAlternatives as u16,
        ]);
        kinds.case_kinds.extend([
            Alternative as u16,
            GuardedRhs as u16,
            GuardedAlternative as u16,
        ]);
        kinds.default_token_kinds.push(WILDCARD as u16);
        kinds.else_kinds.push(ElseClause as u16);
        kinds
            .stmt_kinds
            .extend([BindStmt as u16, ExprStmt as u16, LetStmt as u16]);
        kinds
    }
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for HaskellLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
    const PROJECTION: lignin_ql::ProjectionConfig = lignin_ql::ProjectionConfig {
        list_containers: &[
            "ParamList",
            "CallArgs",
            "StatementLines",
            "LayoutStatements",
            "BracedStatements",
            "DeclLines",
            "LayoutDecls",
            "BracedDecls",
            "AlternativeLines",
            "LayoutAlternatives",
            "BracedAlternatives",
        ],
        list_wrappers: &["StatementLines", "DeclLines", "AlternativeLines"],
        argument_first: &["CallArgument"],
        argument_last: &[],
        resources: None,
        protected_import_tokens: &[],
    };
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for HaskellLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &lignin_db::SingleFileProject;
}

pub fn parse_haskell(source: &str) -> LigninFileTree {
    HaskellLanguage::parse_file(source, None)
}

pub fn parse_haskell_root(source: &str) -> Option<ast::SourceFile> {
    HaskellLanguage::parse_root(source)
}
