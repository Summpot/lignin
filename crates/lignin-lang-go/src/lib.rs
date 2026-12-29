//! Layer 3 Go frontend. The generated Rust sources in `src/generated/` let this crate build
//! without a build script or a dependency on the grammar compiler.

pub mod generated;

use lignin_base::{Digest32, EncodedBoundaryState, LanguageId, RuleId};
use lignin_std::{
    AstNode, BoundaryParseOutput, BoundaryReuseCtx, StaticSyntaxLanguage, TemplateError,
    TemplateGreenArena, TemplateSigil,
};
use lignin_syntax::{BoundaryTermination, LigninFileTree, ParseBoundaryState};

pub use generated::ast;
pub use generated::sem_tables;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GoLanguage;

impl StaticSyntaxLanguage for GoLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type BoundaryState = ParseBoundaryState;
    type RootNode = ast::SourceFile;

    fn rewrite_syntax() -> lignin_std::driver::RewriteSyntax<'static> {
        ast::REWRITE_SYNTAX
    }
    fn raw_first_len(source: &str) -> usize {
        generated::parser_lir::raw_first_len(source)
    }
    fn language_id() -> LanguageId {
        LanguageId(2)
    }

    fn grammar_digest() -> Digest32 {
        generated::parser_lir::GRAMMAR_DIGEST
    }

    fn encode_boundary_state(state: &Self::BoundaryState) -> EncodedBoundaryState {
        state.encode()
    }

    fn decode_boundary_state(raw: &EncodedBoundaryState) -> Self::BoundaryState {
        ParseBoundaryState::decode(raw)
    }

    fn parse_file(source: &str, reuse: Option<&BoundaryReuseCtx<Self>>) -> LigninFileTree {
        if let Some(r) = reuse {
            return generated::parser_lir::parse_file_with_reuse(
                source,
                &r.prev_tree.boundaries,
                r.edit_old_end,
                r.delta,
            );
        }
        generated::parser_lir::parse_file(source)
    }

    fn parse_interface(source: &str) -> LigninFileTree {
        generated::parser_lir::parse_interface(source, BoundaryTermination::ExplicitDelimiter)
    }

    fn parse_boundary(
        rule_id: RuleId,
        slice: &str,
        entry_state: &Self::BoundaryState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<Self::BoundaryState> {
        let (
            tree,
            new_end,
            exit_state,
            actual_term,
            popped_col,
            has_self_attr_write,
            local_imports,
        ) = generated::parser_lir::parse_boundary(rule_id, slice, entry_state, termination);
        BoundaryParseOutput {
            subtree: tree.live_root,
            ast_ids: tree.skeleton_ast_ids,
            new_end,
            exit_state,
            termination: actual_term,
            popped_col,
            has_self_attr_write,
            local_imports,
            diagnostics: tree.diagnostics.iter().cloned().collect(),
            boundary_id: lignin_base::BoundaryId::ROOT,
            rule_id,
        }
    }

    fn parse_template_fragment(
        rule_id: RuleId,
        snippet: &str,
        sigil: Option<&TemplateSigil>,
    ) -> Result<TemplateGreenArena, TemplateError> {
        generated::parser_lir::parse_template_fragment(rule_id, snippet, sigil)
    }
}

#[cfg(feature = "sem")]
impl lignin_sem::StaticSemanticLanguage for GoLanguage {
    fn sem_fact_tables() -> &'static lignin_std::StaticSemFactTables {
        &sem_tables::SEM_FACT_TABLES
    }

    fn scope_config() -> &'static lignin_sem::ScopeLanguageConfig {
        static CFG: std::sync::OnceLock<lignin_sem::ScopeLanguageConfig> =
            std::sync::OnceLock::new();
        CFG.get_or_init(lignin_sem::ScopeLanguageConfig::go)
    }
}

#[cfg(feature = "ql")]
pub fn fact_projector() -> lignin_ql::TableDrivenFactProjector {
    lignin_ql::TableDrivenFactProjector::new(
        std::sync::Arc::new(sem_tables::SEM_FACT_TABLES),
        Some(ast::static_token_text),
    )
    .with_schema(ast::NODE_FIELDS)
}

pub fn parse_go(source: &str) -> LigninFileTree {
    generated::parser_lir::parse_file(source)
}

pub fn parse_go_root(source: &str) -> Option<ast::SourceFile> {
    let tree = parse_go(source);
    let root = lignin_syntax::SyntaxNode::new_root(tree.live_root);
    ast::SourceFile::cast(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLES: &[&str] = &[
        "package main\n\nimport \"fmt\"\n\nfunc main() {\n\tfmt.Println(\"hello\")\n}\n",
        "package auth\n\nimport (\n\t\"os\"\n\t\"io\"\n)\n\nfunc ReadConfig(path string) error {\n\tf, err := os.Open(path)\n\tif err != nil {\n\t\treturn err\n\t}\n\tdefer f.Close()\n\t_ = io.EOF\n\treturn nil\n}\n",
        "package gen\n\nfunc Map[T any, U any](xs []T, fn func(T) U) []U {\n\treturn nil\n}\n",
        "package cf\n\nfunc Loops(cond bool) {\n\tif cond {\n\t\tdefer func() {}()\n\t}\n\tfor {\n\t\tbreak\n\t}\n}\n",
        "package sw\n\nfunc SwitchTest(x int) int {\n\tswitch x {\n\tcase 1:\n\t\tfallthrough\n\tcase 2:\n\t\treturn 20\n\tdefault:\n\t\treturn 0\n\t}\n}\n",
    ];

    #[test]
    fn parses_real_go_samples_lossless_zero_diags() {
        for (i, src) in SAMPLES.iter().enumerate() {
            let tree = parse_go(src);
            assert_eq!(
                tree.live_root.text(ast::static_token_text),
                *src,
                "sample {i} lossless round-trip failed"
            );
            assert!(
                tree.diagnostics.is_empty(),
                "sample {i} had diagnostics: {:?}",
                tree.diagnostics
            );
        }
    }

    #[test]
    fn go_boundary_erasure_isolates_skeleton_digest() {
        let a = "package p\nfunc foo() {\n\tx := 1\n}\n";
        let b = "package p\nfunc foo() {\n\ty := 2\n\tz := y + 3\n}\n";
        let ta = parse_go(a);
        let tb = parse_go(b);
        assert_eq!(
            ta.erased_skeleton.arena.structural_digest,
            tb.erased_skeleton.arena.structural_digest
        );
        assert!(!ta.boundaries.entries.is_empty());
    }

    #[test]
    fn go_truncation_always_terminates_and_is_lossless() {
        let full =
            "package p\nfunc f(x int) int {\n\tif x > 0 {\n\t\treturn x\n\t}\n\treturn 0\n}\n";
        for end in 0..=full.len() {
            if !full.is_char_boundary(end) {
                continue;
            }
            let prefix = &full[..end];
            let tree = parse_go(prefix);
            assert_eq!(
                tree.live_root.text(ast::static_token_text),
                prefix,
                "lossless failed at prefix len {end}"
            );
        }
    }
}
