//! CSS frontend for Lignin.

#[cfg(feature = "workspace")]
mod project;

pub mod generated;
pub use generated::{ast, sem_tables};

use lignin_std::{GeneratedParser, RewriteSyntax, StaticSyntaxLanguage};
use lignin_syntax::LigninFileTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CssLanguage;

impl StaticSyntaxLanguage for CssLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::Stylesheet;
    const EXTENSIONS: &'static [&'static str] = &["css"];
    const PARSER: &'static GeneratedParser = &generated::parser_lir::PARSER;
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for CssLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;

    const SCOPE: lignin_sem::ScopeLanguageConfig = lignin_sem::ScopeLanguageConfig {
        language_name: Self::SEM_TABLES.language_name,
        parse_import: |site| {
            let path = site.text(site.node, site.path_slot)?;
            let path = path.trim();
            let path = if let Some(call) = path.strip_suffix(')') {
                let (name, value) = call.split_once('(')?;
                if !name.eq_ignore_ascii_case("url") {
                    return None;
                }
                value.trim()
            } else {
                path
            };
            let path = path.trim_matches(['\'', '"']);
            let local = path.split(['?', '#']).next()?;
            if local.is_empty() || local.contains(':') || local.starts_with("//") {
                return None;
            }
            Some(lignin_sem::ParsedImport {
                path: local.into(),
                relative_level: 0,
                star: false,
                bindings: vec![],
            })
        },
        ..lignin_sem::ScopeLanguageConfig::DEFAULT
    };
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for CssLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
}

pub fn parse_css(source: &str) -> LigninFileTree {
    CssLanguage::parse_file(source, None)
}

pub fn parse_css_root(source: &str) -> Option<ast::Stylesheet> {
    CssLanguage::parse_root(source)
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for CssLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &Self;
}
