use std::hash::Hash;
use std::marker::PhantomData;

use lignin_base::{Digest32, EncodedLexState, LanguageId, RuleId};
use lignin_syntax::{BoundaryTermination, LigninFileTree};

use crate::ast::{
    AstNode, BoundaryParseOutput, BoundaryReuseCtx, DynBoundaryReuseCtx, LexStateSnapshotTrait,
    RawSyntaxKind, TemplateError, TemplateGreenArena, TemplateSigil,
};

pub trait StaticSyntaxLanguage: Copy + Eq + Hash + Send + Sync + 'static {
    type SyntaxKind: RawSyntaxKind;
    type LexState: LexStateSnapshotTrait;
    type RootNode: AstNode<Lang = Self>;

    fn language_id() -> LanguageId;
    fn grammar_digest() -> Digest32;
    fn encode_lex_state(state: &Self::LexState) -> EncodedLexState;
    fn decode_lex_state(raw: &EncodedLexState) -> Self::LexState;

    fn parse_file(source: &str, reuse: Option<&BoundaryReuseCtx<Self>>) -> LigninFileTree;
    fn parse_boundary(
        rule_id: RuleId,
        slice: &str,
        entry_state: &Self::LexState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<Self::LexState>;
    fn parse_template_fragment(
        rule_id: RuleId,
        snippet: &str,
        sigil: TemplateSigil,
    ) -> Result<TemplateGreenArena, TemplateError>;
}

pub trait SyntaxDriver: Send + Sync + 'static {
    fn language_id(&self) -> LanguageId;
    fn digest(&self) -> Digest32;
    fn parse_file(&self, source: &str, reuse: Option<&DynBoundaryReuseCtx>) -> LigninFileTree;
    fn parse_boundary(
        &self,
        rule_id: RuleId,
        slice: &str,
        entry_state: &EncodedLexState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<EncodedLexState>;
    fn parse_template_fragment(
        &self,
        rule_id: RuleId,
        snippet: &str,
        sigil: TemplateSigil,
    ) -> Result<TemplateGreenArena, TemplateError>;
}

pub struct StaticSyntaxAdapter<L: StaticSyntaxLanguage>(pub PhantomData<L>);

impl<L: StaticSyntaxLanguage> Default for StaticSyntaxAdapter<L> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<L: StaticSyntaxLanguage> SyntaxDriver for StaticSyntaxAdapter<L> {
    fn language_id(&self) -> LanguageId {
        L::language_id()
    }

    fn digest(&self) -> Digest32 {
        L::grammar_digest()
    }

    fn parse_file(&self, source: &str, reuse: Option<&DynBoundaryReuseCtx>) -> LigninFileTree {
        let converted = reuse.map(|r| BoundaryReuseCtx::<L> {
            prev_tree: std::sync::Arc::clone(&r.prev_tree),
            _marker: PhantomData,
        });
        L::parse_file(source, converted.as_ref())
    }

    fn parse_boundary(
        &self,
        rule_id: RuleId,
        slice: &str,
        entry_state: &EncodedLexState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<EncodedLexState> {
        let decoded = L::decode_lex_state(entry_state);
        let out = L::parse_boundary(rule_id, slice, &decoded, termination);
        BoundaryParseOutput {
            subtree: out.subtree,
            ast_ids: out.ast_ids,
            new_end: out.new_end,
            exit_state: L::encode_lex_state(&out.exit_state),
            termination: out.termination,
            popped_col_8: out.popped_col_8,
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
        sigil: TemplateSigil,
    ) -> Result<TemplateGreenArena, TemplateError> {
        L::parse_template_fragment(rule_id, snippet, sigil)
    }
}
