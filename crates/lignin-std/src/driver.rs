use std::hash::Hash;
use std::marker::PhantomData;

use lignin_base::{Digest32, LanguageId, RuleId};
use lignin_syntax::{
    BoundaryReparseResult, BoundaryReuseCtx, BoundaryTable, BoundaryTermination, LigninFileTree,
    ParseBoundaryState, SyntaxNode,
};

use crate::ast::{AstNode, RawSyntaxKind, TemplateError, TemplateGreenArena, TemplateSigil};

#[derive(Clone, Copy, Debug)]
pub struct RewriteSyntax<'a> {
    pub slots: &'a [(u16, usize, u32, u8)],
    pub operators: &'a [(u16, u32)],
    pub expressions: &'a [u16],
    pub statement: Option<u16>,
    pub layout: bool,
    pub asi: bool,
}

/// One set of typed entry points emitted alongside each Rust parser.
pub struct GeneratedParser {
    pub digest: Digest32,
    pub raw_first_len: fn(&str) -> usize,
    pub parse_file: fn(&str) -> LigninFileTree,
    pub parse_file_with_reuse: fn(&str, &BoundaryTable, u32, isize) -> LigninFileTree,
    pub parse_interface: fn(&str, BoundaryTermination) -> LigninFileTree,
    pub parse_boundary:
        fn(RuleId, &str, &ParseBoundaryState, BoundaryTermination) -> BoundaryReparseResult,
    pub parse_template_fragment:
        fn(RuleId, &str, Option<&TemplateSigil>) -> Result<TemplateGreenArena, TemplateError>,
}

pub trait StaticSyntaxLanguage: Copy + Eq + Hash + Send + Sync + 'static {
    type SyntaxKind: RawSyntaxKind;
    type RootNode: AstNode<Lang = Self>;
    const ID: LanguageId;
    const EXTENSIONS: &'static [&'static str];
    const PARSER: &'static GeneratedParser;
    const REWRITE_SYNTAX: RewriteSyntax<'static>;
    const INTERFACE: Option<BoundaryTermination> = None;

    fn static_token_text(kind: u16) -> Option<&'static str> {
        Self::SyntaxKind::from_raw(kind).static_text()
    }

    fn parse_file(source: &str, reuse: Option<&BoundaryReuseCtx>) -> LigninFileTree {
        match reuse {
            Some(r) => {
                (Self::PARSER.parse_file_with_reuse)(source, &r.boundaries, r.edit_old_end, r.delta)
            }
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

pub trait SyntaxDriver: Send + Sync + 'static {
    fn rewrite_syntax(&self) -> RewriteSyntax<'_>;
    fn raw_first_len(&self, source: &str) -> usize;
    fn language_id(&self) -> LanguageId;
    fn digest(&self) -> Digest32;
    fn static_token_text(&self, _kind: u16) -> Option<&str> {
        None
    }
    fn parse_file(&self, source: &str, reuse: Option<&BoundaryReuseCtx>) -> LigninFileTree;
    fn parse_interface(&self, source: &str) -> LigninFileTree {
        self.parse_file(source, None)
    }
    fn parse_boundary(
        &self,
        rule_id: RuleId,
        slice: &str,
        entry_state: &ParseBoundaryState,
        termination: BoundaryTermination,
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

impl<L: StaticSyntaxLanguage> SyntaxDriver for StaticSyntaxAdapter<L> {
    fn rewrite_syntax(&self) -> RewriteSyntax<'_> {
        L::REWRITE_SYNTAX
    }
    fn raw_first_len(&self, source: &str) -> usize {
        (L::PARSER.raw_first_len)(source)
    }
    fn language_id(&self) -> LanguageId {
        L::ID
    }

    fn digest(&self) -> Digest32 {
        L::PARSER.digest
    }

    fn static_token_text(&self, kind: u16) -> Option<&str> {
        L::static_token_text(kind)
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
        termination: BoundaryTermination,
    ) -> BoundaryReparseResult {
        (L::PARSER.parse_boundary)(rule_id, slice, entry_state, termination)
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
