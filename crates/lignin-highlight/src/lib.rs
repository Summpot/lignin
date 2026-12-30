//! Syntax highlighting over an existing Lignin tree. All ranges are half-open
//! UTF-8 byte ranges. No editor, workspace, or bundled grammar is required.
//!
//! ```
//! use lignin_highlight::Highlighter;
//! use lignin_lang_python::{PythonLanguage, ast, parse_python};
//!
//! let tree = parse_python("print(1)");
//! let highlighter = Highlighter::new::<PythonLanguage>(ast::NODE_FIELDS);
//! let spans = highlighter.highlight(&tree);
//! assert_eq!(spans[0].kind, lignin_highlight::HighlightKind::Function);
//! ```

mod classify;
mod query;

use std::collections::BTreeMap;

use lignin_base::TextRange;
use lignin_std::{RawSyntaxKind, StaticSyntaxLanguage};
use lignin_syntax::{LigninFileTree, SyntaxElement, SyntaxNode, SyntaxToken, TriviaKind};

pub use query::highlight_query;

/// Syntactic roles. Only the syntax at the occurrence is considered, so a
/// parameter declaration and a subsequent reference can have different roles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HighlightKind {
    Comment,
    Keyword,
    String,
    Regexp,
    Number,
    Boolean,
    Null,
    Variable,
    Parameter,
    Function,
    Method,
    Property,
    Type,
    Namespace,
    Tag,
    Attribute,
    Operator,
    Punctuation,
    Invalid,
}

impl HighlightKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::Keyword => "keyword",
            Self::String => "string",
            Self::Regexp => "regexp",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::Null => "null",
            Self::Variable => "variable",
            Self::Parameter => "parameter",
            Self::Function => "function",
            Self::Method => "method",
            Self::Property => "property",
            Self::Type => "type",
            Self::Namespace => "namespace",
            Self::Tag => "tag",
            Self::Attribute => "attribute",
            Self::Operator => "operator",
            Self::Punctuation => "punctuation",
            Self::Invalid => "invalid",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HighlightSpan {
    pub range: TextRange,
    pub kind: HighlightKind,
}

type Fields = &'static [(&'static str, usize)];
/// Use the generated language's `ast::NODE_FIELDS` table.
pub type NodeFields = &'static [(u16, &'static str, Fields)];

/// A reusable index over a single language's generated syntax metadata.
pub struct Highlighter {
    language: &'static str,
    nodes: BTreeMap<u16, (&'static str, Fields)>,
    text: fn(u16) -> Option<&'static str>,
    name: fn(u16) -> String,
}

impl Highlighter {
    pub fn new<L: StaticSyntaxLanguage>(fields: NodeFields) -> Self {
        Self {
            language: L::PARSER.name,
            nodes: fields
                .iter()
                .map(|&(id, name, fields)| (id, (name, fields)))
                .collect(),
            text: L::static_token_text,
            name: |kind| format!("{:?}", L::SyntaxKind::from_raw(kind)),
        }
    }

    /// The field owning a particular slot, for nodes and tokens alike.
    pub fn field(&self, parent: u16, slot: usize) -> Option<&'static str> {
        self.nodes
            .get(&parent)?
            .1
            .iter()
            .find_map(|&(field, index)| (index == slot).then_some(field))
    }

    fn node_name(&self, node: &SyntaxNode) -> &'static str {
        self.nodes.get(&node.kind()).map_or("", |info| info.0)
    }

    /// Collect all nonempty highlights in source order without reparsing.
    pub fn highlight(&self, tree: &LigninFileTree) -> Vec<HighlightSpan> {
        let root = SyntaxNode::new_root(tree.live_root.clone());
        let mut stack = vec![SyntaxElement::Node(root)];
        let mut names = BTreeMap::new();
        let mut result = Vec::new();
        while let Some(element) = stack.pop() {
            match element {
                SyntaxElement::Node(node) => {
                    stack.extend(node.children_with_tokens(self.text).into_iter().rev());
                }
                SyntaxElement::Token(token) => {
                    let name = names
                        .entry(token.kind())
                        .or_insert_with(|| (self.name)(token.kind()));
                    self.highlight_token(&token, name, |span| result.push(span));
                }
            }
        }
        result
    }

    /// For consumers already walking a tree, reuse the generated syntax kind
    /// name and emit this token's highlights, including comments on virtual EOF.
    pub fn highlight_token(
        &self,
        token: &SyntaxToken,
        name: &str,
        mut emit: impl FnMut(HighlightSpan),
    ) {
        let comment = |(kind, range): (TriviaKind, TextRange)| {
            (matches!(
                kind,
                TriviaKind::LineComment | TriviaKind::BlockComment | TriviaKind::Shebang
            ) && range.start < range.end)
                .then_some(HighlightSpan {
                    range,
                    kind: HighlightKind::Comment,
                })
        };
        token
            .leading_trivia()
            .filter_map(comment)
            .for_each(&mut emit);
        let range = token.token_text_range(self.text);
        if range.start < range.end
            && let Some(kind) = self.classify(token, name)
        {
            emit(HighlightSpan { range, kind });
        }
        token
            .trailing_trivia(self.text)
            .filter_map(comment)
            .for_each(emit);
    }
}
