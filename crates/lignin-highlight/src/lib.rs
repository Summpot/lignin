//! Syntax highlighting over an existing Lignin tree. All ranges are half-open
//! UTF-8 byte ranges. No editor, workspace, or bundled grammar is required.
//!
//! Context rules use numeric paths through the generated schema. The same
//! highlighter can visit a complete tree or individual tokens.

mod classify;
mod query;

use lignin_base::TextRange;
use lignin_std::{StaticSyntaxLanguage, highlight::HighlightTable};
use lignin_syntax::{LigninFileTree, SyntaxElement, SyntaxNode, SyntaxToken, TriviaKind};

pub use lignin_std::highlight::HighlightKind;
pub use query::highlight_query;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HighlightSpan {
    pub range: TextRange,
    pub kind: HighlightKind,
}

/// A reusable view of a language's generated highlighting metadata.
pub struct Highlighter {
    table: &'static HighlightTable,
    text: fn(u16) -> Option<&'static str>,
}

impl Highlighter {
    pub fn new<L: StaticSyntaxLanguage>() -> Self {
        Self::from_table(L::HIGHLIGHT, L::static_token_text)
    }

    pub const fn from_table(
        table: &'static HighlightTable,
        text: fn(u16) -> Option<&'static str>,
    ) -> Self {
        Self { table, text }
    }

    /// Collect all nonempty highlights in source order without reparsing.
    pub fn highlight(&self, tree: &LigninFileTree) -> Vec<HighlightSpan> {
        let root = SyntaxNode::new_root(tree.live_root.clone());
        let mut stack = vec![SyntaxElement::Node(root)];
        let mut result = Vec::new();
        while let Some(element) = stack.pop() {
            match element {
                SyntaxElement::Node(node) => {
                    stack.extend(node.children_with_tokens(self.text).into_iter().rev());
                }
                SyntaxElement::Token(token) => {
                    self.highlight_token(&token, |span| result.push(span));
                }
            }
        }
        result
    }

    /// Emit one token and its trivia, including comments on virtual EOF.
    pub fn highlight_token(&self, token: &SyntaxToken, mut emit: impl FnMut(HighlightSpan)) {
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
            && let Some(kind) = self.classify(token)
        {
            emit(HighlightSpan { range, kind });
        }
        token
            .trailing_trivia(self.text)
            .filter_map(comment)
            .for_each(emit);
    }
}
