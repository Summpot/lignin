use std::hash::Hash;
use std::marker::PhantomData;

use lignin_base::{Digest32, EncodedBoundaryState, LanguageId, RuleId};
use lignin_syntax::{BoundaryTermination, LigninFileTree};

use crate::ast::{
    AstNode, BoundaryParseOutput, BoundaryReuseCtx, DynBoundaryReuseCtx, ParseBoundaryStateTrait,
    RawSyntaxKind, TemplateError, TemplateGreenArena, TemplateSigil,
};

#[derive(Clone, Copy, Debug)]
pub struct RewriteSyntax<'a> {
    pub slots: &'a [(u16, usize, u32, u8)],
    pub operators: &'a [(u16, u32)],
    pub expressions: &'a [u16],
    pub statement: Option<u16>,
    pub layout: bool,
    pub asi: bool,
}

pub trait StaticSyntaxLanguage: Copy + Eq + Hash + Send + Sync + 'static {
    type SyntaxKind: RawSyntaxKind;
    type BoundaryState: ParseBoundaryStateTrait;
    type RootNode: AstNode<Lang = Self>;

    fn rewrite_syntax() -> RewriteSyntax<'static>;
    fn raw_first_len(source: &str) -> usize;
    fn language_id() -> LanguageId;
    fn grammar_digest() -> Digest32;
    fn encode_boundary_state(state: &Self::BoundaryState) -> EncodedBoundaryState;
    fn decode_boundary_state(raw: &EncodedBoundaryState) -> Self::BoundaryState;

    fn parse_file(source: &str, reuse: Option<&BoundaryReuseCtx<Self>>) -> LigninFileTree;
    fn parse_interface(source: &str) -> LigninFileTree {
        Self::parse_file(source, None)
    }
    fn parse_boundary(
        rule_id: RuleId,
        slice: &str,
        entry_state: &Self::BoundaryState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<Self::BoundaryState>;
    fn parse_template_fragment(
        rule_id: RuleId,
        snippet: &str,
        sigil: Option<&TemplateSigil>,
    ) -> Result<TemplateGreenArena, TemplateError>;
}

pub trait SyntaxDriver: Send + Sync + 'static {
    fn rewrite_syntax(&self) -> RewriteSyntax<'_>;
    fn raw_first_len(&self, source: &str) -> usize;
    fn language_id(&self) -> LanguageId;
    fn digest(&self) -> Digest32;
    fn static_token_text(&self, _kind: u16) -> Option<&str> {
        None
    }
    fn static_token_text_fn(&self) -> fn(u16) -> Option<&'static str> {
        |_| None
    }
    fn parse_file(&self, source: &str, reuse: Option<&DynBoundaryReuseCtx>) -> LigninFileTree;
    fn parse_interface(&self, source: &str) -> LigninFileTree {
        self.parse_file(source, None)
    }
    fn parse_boundary(
        &self,
        rule_id: RuleId,
        slice: &str,
        entry_state: &EncodedBoundaryState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<EncodedBoundaryState>;
    fn parse_template_fragment(
        &self,
        rule_id: RuleId,
        snippet: &str,
        sigil: Option<&TemplateSigil>,
    ) -> Result<TemplateGreenArena, TemplateError>;
}

pub struct StaticSyntaxAdapter<L: StaticSyntaxLanguage>(pub PhantomData<L>);

impl<L: StaticSyntaxLanguage> Default for StaticSyntaxAdapter<L> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<L: StaticSyntaxLanguage> SyntaxDriver for StaticSyntaxAdapter<L> {
    fn rewrite_syntax(&self) -> RewriteSyntax<'_> {
        L::rewrite_syntax()
    }
    fn raw_first_len(&self, source: &str) -> usize {
        L::raw_first_len(source)
    }
    fn language_id(&self) -> LanguageId {
        L::language_id()
    }

    fn digest(&self) -> Digest32 {
        L::grammar_digest()
    }

    fn static_token_text(&self, kind: u16) -> Option<&str> {
        L::SyntaxKind::from_raw(kind).static_text()
    }

    fn static_token_text_fn(&self) -> fn(u16) -> Option<&'static str> {
        |raw| L::SyntaxKind::from_raw(raw).static_text()
    }

    fn parse_file(&self, source: &str, reuse: Option<&DynBoundaryReuseCtx>) -> LigninFileTree {
        let converted = reuse.map(|r| BoundaryReuseCtx::<L> {
            prev_tree: std::sync::Arc::clone(&r.prev_tree),
            edit_old_end: r.edit_old_end,
            delta: r.delta,
            _marker: PhantomData,
        });
        L::parse_file(source, converted.as_ref())
    }

    fn parse_interface(&self, source: &str) -> LigninFileTree {
        L::parse_interface(source)
    }

    fn parse_boundary(
        &self,
        rule_id: RuleId,
        slice: &str,
        entry_state: &EncodedBoundaryState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<EncodedBoundaryState> {
        let decoded = L::decode_boundary_state(entry_state);
        let out = L::parse_boundary(rule_id, slice, &decoded, termination);
        BoundaryParseOutput {
            subtree: out.subtree,
            ast_ids: out.ast_ids,
            new_end: out.new_end,
            exit_state: L::encode_boundary_state(&out.exit_state),
            termination: out.termination,
            popped_col: out.popped_col,
            has_self_attr_write: out.has_self_attr_write,
            local_imports: out.local_imports,
            diagnostics: out.diagnostics,
            boundary_id: out.boundary_id,
            rule_id: out.rule_id,
        }
    }

    fn parse_template_fragment(
        &self,
        rule_id: RuleId,
        snippet: &str,
        sigil: Option<&TemplateSigil>,
    ) -> Result<TemplateGreenArena, TemplateError> {
        L::parse_template_fragment(rule_id, snippet, sigil)
    }
}
