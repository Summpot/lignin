use std::hash::Hash;
use std::marker::PhantomData;

use lignin_base::{Digest32, RuleId};
use lignin_syntax::{
    BoundaryReparseResult, BoundaryReuseCtx, BoundaryTermination, LigninFileTree,
    ParseBoundaryState, SyntaxNode,
};

use crate::ast::{AstNode, RawSyntaxKind, TemplateError, TemplateGreenArena, TemplateSigil};

#[derive(Clone, Copy, Debug, Default)]
pub struct RewriteSyntax<'a> {
    pub slots: &'a [(u16, usize, u32, u8)],
    pub operators: &'a [(u16, u32)],
    pub expressions: &'a [u16],
    pub entries: &'a [u16],
    pub layout: bool,
    pub asi_triggers: &'a [u16],
}

/// One set of typed entry points emitted alongside each Rust parser.
pub struct GeneratedParser {
    pub name: &'static str,
    pub digest: Digest32,
    pub raw_tokens: fn(&str) -> Vec<RawToken>,
    pub parse_file: fn(&str) -> LigninFileTree,
    pub parse_file_with_reuse: fn(&str, &BoundaryReuseCtx) -> LigninFileTree,
    pub parse_interface: fn(&str, BoundaryTermination) -> LigninFileTree,
    /// Parse one body at the start of the supplied suffix with full lookahead.
    pub parse_boundary: fn(RuleId, &str, &ParseBoundaryState) -> BoundaryReparseResult,
    pub parse_template_fragment:
        fn(RuleId, &str, Option<&TemplateSigil>) -> Result<TemplateGreenArena, TemplateError>,
}

pub trait StaticSyntaxLanguage: Copy + Eq + Hash + Send + Sync + 'static {
    type SyntaxKind: RawSyntaxKind;
    type RootNode: AstNode<Lang = Self>;
    const EXTENSIONS: &'static [&'static str];
    const PARSER: &'static GeneratedParser;
    const HIGHLIGHT: &'static crate::highlight::HighlightTable;
    const REWRITE_SYNTAX: RewriteSyntax<'static>;
    const INTERFACE: Option<BoundaryTermination> = None;

    fn static_token_text(kind: u16) -> Option<&'static str> {
        Self::SyntaxKind::from_raw(kind).static_text()
    }

    fn parse_file(source: &str, reuse: Option<&BoundaryReuseCtx>) -> LigninFileTree {
        match reuse {
            Some(r) => (Self::PARSER.parse_file_with_reuse)(source, r),
            None => (Self::PARSER.parse_file)(source),
        }
    }

    fn parse_root(source: &str) -> Option<Self::RootNode> {
        Self::RootNode::cast(SyntaxNode::new_root(
            Self::parse_file(source, None).live_root,
        ))
    }

    fn parse_interface(source: &str) -> LigninFileTree {
        match Self::INTERFACE {
            Some(mode) => (Self::PARSER.parse_interface)(source, mode),
            None => Self::parse_file(source, None),
        }
    }
}

/// A default-mode token before layout filtering or semicolon insertion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawToken {
    pub kind: u16,
    pub range: std::ops::Range<usize>,
}

/// Scan on demand so header readers can stop early. End offsets are absolute.
pub fn scan_raw_tokens(
    source: &str,
    scan: impl Fn(usize) -> (u16, usize),
) -> impl Iterator<Item = RawToken> {
    let mut start = 0;
    std::iter::from_fn(move || {
        if start == source.len() {
            return None;
        }
        let (kind, end) = scan(start);
        if end <= start || !source.is_char_boundary(end) {
            return None;
        }
        let range = start..end;
        start = end;
        Some(RawToken { kind, range })
    })
    .fuse()
}

/// Materialize the token stream for rewrite drivers. Source files average
/// a few bytes per token. Bound the estimate for long strings and comments.
pub fn collect_raw_tokens(
    source_len: usize,
    tokens: impl Iterator<Item = RawToken>,
) -> Vec<RawToken> {
    let capacity = source_len.min((source_len / 3).clamp(4, 1024));
    let mut result = Vec::with_capacity(capacity);
    result.extend(tokens);
    result
}

pub trait RewriteDriver: Send + Sync {
    fn rewrite_syntax(&self) -> RewriteSyntax<'_>;
    fn raw_tokens(&self, source: &str) -> Vec<RawToken>;
    fn static_token_text(&self, kind: u16) -> Option<&str>;
}

pub trait SyntaxDriver: RewriteDriver + 'static {
    fn digest(&self) -> Digest32;
    fn parse_file(&self, source: &str, reuse: Option<&BoundaryReuseCtx>) -> LigninFileTree;
    fn parse_interface(&self, source: &str) -> LigninFileTree {
        self.parse_file(source, None)
    }
    fn parse_boundary(
        &self,
        rule_id: RuleId,
        slice: &str,
        entry_state: &ParseBoundaryState,
    ) -> BoundaryReparseResult;
    fn parse_template_fragment(
        &self,
        rule_id: RuleId,
        snippet: &str,
        sigil: Option<&TemplateSigil>,
    ) -> Result<TemplateGreenArena, TemplateError>;
}

/// Token spellings live in generated Rust for bundled grammars and in the parser
/// instance for dynamically loaded ones. Borrow both for the duration of a lookup.
#[derive(Clone)]
pub enum TokenText {
    Static(fn(u16) -> Option<&'static str>),
    Dynamic(std::sync::Arc<dyn SyntaxDriver>),
}

impl TokenText {
    pub fn get(&self, kind: u16) -> Option<&str> {
        match self {
            Self::Static(lookup) => lookup(kind),
            Self::Dynamic(driver) => driver.static_token_text(kind),
        }
    }
}

pub struct StaticSyntaxAdapter<L: StaticSyntaxLanguage>(pub PhantomData<L>);

impl<L: StaticSyntaxLanguage> Default for StaticSyntaxAdapter<L> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<L: StaticSyntaxLanguage> RewriteDriver for StaticSyntaxAdapter<L> {
    fn rewrite_syntax(&self) -> RewriteSyntax<'_> {
        L::REWRITE_SYNTAX
    }
    fn raw_tokens(&self, source: &str) -> Vec<RawToken> {
        (L::PARSER.raw_tokens)(source)
    }
    fn static_token_text(&self, kind: u16) -> Option<&str> {
        L::static_token_text(kind)
    }
}

impl<L: StaticSyntaxLanguage> SyntaxDriver for StaticSyntaxAdapter<L> {
    fn digest(&self) -> Digest32 {
        L::PARSER.digest
    }

    fn parse_file(&self, source: &str, reuse: Option<&BoundaryReuseCtx>) -> LigninFileTree {
        L::parse_file(source, reuse)
    }

    fn parse_interface(&self, source: &str) -> LigninFileTree {
        L::parse_interface(source)
    }

    fn parse_boundary(
        &self,
        rule_id: RuleId,
        slice: &str,
        entry_state: &ParseBoundaryState,
    ) -> BoundaryReparseResult {
        (L::PARSER.parse_boundary)(rule_id, slice, entry_state)
    }

    fn parse_template_fragment(
        &self,
        rule_id: RuleId,
        snippet: &str,
        sigil: Option<&TemplateSigil>,
    ) -> Result<TemplateGreenArena, TemplateError> {
        (L::PARSER.parse_template_fragment)(rule_id, snippet, sigil)
    }
}

#[test]
fn raw_scan_stops_at_the_requested_prefix_and_checks_utf8_boundaries() {
    let mut tokens = scan_raw_tokens("α body", |offset| {
        assert_eq!(offset, 0, "scanned past the requested token");
        (1, "α".len())
    });
    assert_eq!(tokens.next().unwrap().range, 0..2);
    for end in [0, 1, 3] {
        assert_eq!(scan_raw_tokens("α", |_| (1, end)).next(), None);
    }
}
