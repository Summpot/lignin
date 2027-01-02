//! Fluent (.ftl) frontend for Lignin.

#[rustfmt::skip]
pub mod generated;
pub use generated::{ast, sem_tables};

use lignin_base::RuleId;
use lignin_std::{
    GeneratedParser, RewriteSyntax, StaticSyntaxLanguage, TemplateError, TemplateGreenArena,
    TemplateSigil,
};
use lignin_syntax::{LigninFileTree, SyntaxElement, SyntaxNode};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FluentLanguage;

impl StaticSyntaxLanguage for FluentLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type RootNode = ast::Resource;
    const EXTENSIONS: &'static [&'static str] = &["ftl"];
    const PARSER: &'static GeneratedParser = &GeneratedParser {
        parse_template_fragment,
        ..generated::parser_lir::PARSER
    };
    const HIGHLIGHT: &'static lignin_std::highlight::HighlightTable = &ast::HIGHLIGHT_TABLE;
    const REWRITE_SYNTAX: RewriteSyntax<'static> = ast::REWRITE_SYNTAX;
}

// Fluent identifiers must start with an ASCII letter. Mask holes with a
// byte-length-preserving identifier so the source lexer can stay strict.
fn parse_template_fragment(
    rule: RuleId,
    snippet: &str,
    sigil: Option<&TemplateSigil>,
) -> Result<TemplateGreenArena, TemplateError> {
    let parse = generated::parser_lir::parse_template_fragment;
    let Some(sigil) = sigil else {
        return parse(rule, snippet, None);
    };
    let holes = sigil.holes(snippet)?;
    let mut masked = snippet.to_owned();
    for hole in &holes {
        masked.replace_range(hole.range.clone(), &"x".repeat(hole.range.len()));
    }
    let mut fragment = parse(rule, &masked, None)?;

    // A capture must span a whole token. In particular it cannot be part
    // of a longer identifier, a quoted string, or a comment.
    let mut slots = Vec::with_capacity(holes.len());
    let mut stack = vec![SyntaxElement::Node(SyntaxNode::new_root(
        fragment.root.clone(),
    ))];
    while let Some(element) = stack.pop() {
        let Some(hole) = holes.get(slots.len()) else {
            break;
        };
        match element {
            SyntaxElement::Node(node) => {
                stack.extend(
                    node.children_with_tokens(ast::static_token_text)
                        .into_iter()
                        .rev(),
                );
            }
            SyntaxElement::Token(token) => {
                let range = token.token_text_range(ast::static_token_text);
                if range.start.to_usize() == hole.range.start
                    && range.end.to_usize() == hole.range.end
                {
                    slots.push((hole.range.start, token.parent().green().node));
                }
            }
        }
    }
    if let Some(hole) = holes.get(slots.len()) {
        return Err(TemplateError {
            message: format!("expected a whole token at byte {}", hole.range.start).into(),
        });
    }
    fragment.meta_var_slots = slots.into();
    Ok(fragment)
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for FluentLanguage {
    const SEM_TABLES: &'static lignin_std::StaticSemFactTables = &sem_tables::SEM_FACT_TABLES;

    const SCOPE: lignin_sem::ScopeLanguageConfig = lignin_sem::ScopeLanguageConfig {
        language_name: Self::SEM_TABLES.language_name,
        ..lignin_sem::ScopeLanguageConfig::DEFAULT
    };
}

#[cfg(feature = "ql")]
impl lignin_ql::StaticQueryLanguage for FluentLanguage {
    const NODE_FIELDS: lignin_ql::StaticNodeFields = ast::NODE_FIELDS;
    const PROJECTION: lignin_ql::ProjectionConfig = lignin_ql::ProjectionConfig {
        list_containers: &["CallArguments", "Resource", "Pattern"],
        list_wrappers: &[],
        argument_first: &[],
        argument_last: &["NamedArgument"],
        resources: None,
        protected_import_tokens: &[],
    };
}

pub fn parse_fluent(source: &str) -> LigninFileTree {
    FluentLanguage::parse_file(source, None)
}

pub fn parse_fluent_root(source: &str) -> Option<ast::Resource> {
    FluentLanguage::parse_root(source)
}

#[cfg(feature = "workspace")]
impl lignin_db::StaticWorkspaceLanguage for FluentLanguage {
    const PROJECT: &'static dyn lignin_db::ProjectLanguage = &lignin_db::SingleFileProject;
}
