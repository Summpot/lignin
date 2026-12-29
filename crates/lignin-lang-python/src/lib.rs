//! Layer 3 Python 3 frontend. The generated Rust sources in `src/generated/` let this crate build
//! without a build script or a dependency on the grammar compiler.

pub mod generated;
pub mod typeshed;

use lignin_base::{Digest32, EncodedBoundaryState, LanguageId, RuleId};
use lignin_std::{
    AstNode, BoundaryParseOutput, BoundaryReuseCtx, StaticSyntaxLanguage, TemplateError,
    TemplateGreenArena, TemplateSigil,
};
use lignin_syntax::{BoundaryTermination, LigninFileTree, ParseBoundaryState};

pub use generated::ast;
pub use generated::sem_tables;
pub use typeshed::embedded_typeshed_stubs;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PythonLanguage;

impl StaticSyntaxLanguage for PythonLanguage {
    type SyntaxKind = ast::SyntaxKind;
    type BoundaryState = ParseBoundaryState;
    type RootNode = ast::Module;

    fn rewrite_syntax() -> lignin_std::driver::RewriteSyntax<'static> {
        ast::REWRITE_SYNTAX
    }
    fn raw_first_len(source: &str) -> usize {
        generated::parser_lir::raw_first_len(source)
    }
    fn language_id() -> LanguageId {
        LanguageId(1)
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
        generated::parser_lir::parse_interface(
            source,
            BoundaryTermination::LayoutDedent { body_min_col: 0 },
        )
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
impl lignin_sem::StaticSemanticLanguage for PythonLanguage {
    fn sem_fact_tables() -> &'static lignin_std::StaticSemFactTables {
        &sem_tables::SEM_FACT_TABLES
    }

    fn scope_config() -> &'static lignin_sem::ScopeLanguageConfig {
        static CFG: std::sync::OnceLock<lignin_sem::ScopeLanguageConfig> =
            std::sync::OnceLock::new();
        CFG.get_or_init(lignin_sem::ScopeLanguageConfig::python)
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

pub fn parse_python(source: &str) -> LigninFileTree {
    generated::parser_lir::parse_file(source)
}

pub fn parse_python_root(source: &str) -> Option<ast::Module> {
    let tree = parse_python(source);
    let root = lignin_syntax::SyntaxNode::new_root(tree.live_root);
    ast::Module::cast(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLES: &[&str] = &[
        "import os\nfrom pathlib import Path\n",
        "def add(a: int, b: int) -> int:\n    return a + b\n",
        "class User:\n    def __init__(self, name: str):\n        self.name = name\n    def greet(self) -> str:\n        return self.name\n",
        "def read_all(p):\n    with open(p) as f:\n        data = f.read()\n    return data\n",
        "def safe(x):\n    try:\n        return x + 1\n    except Exception as e:\n        return 0\n    finally:\n        pass\n",
        "def check(x):\n    if x > 0:\n        return 1\n    elif x == 0:\n        return 0\n    else:\n        return -1\n",
    ];

    #[test]
    fn parses_real_python_samples_lossless_zero_diags() {
        for (i, src) in SAMPLES.iter().enumerate() {
            let tree = parse_python(src);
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
    fn python_boundary_erasure_isolates_skeleton_digest() {
        let a = "def foo(x):\n    return x + 1\n";
        let b = "def foo(x):\n    y = x * 2\n    return y + 99\n";
        let ta = parse_python(a);
        let tb = parse_python(b);
        assert_eq!(
            ta.erased_skeleton.arena.structural_digest,
            tb.erased_skeleton.arena.structural_digest
        );
        assert!(!ta.boundaries.entries.is_empty());
    }

    #[test]
    fn python_truncation_always_terminates_and_is_lossless() {
        let full = "class A:\n    def f(self, x):\n        if x:\n            return x\n        return 0\n";
        for end in 0..=full.len() {
            if !full.is_char_boundary(end) {
                continue;
            }
            let prefix = &full[..end];
            let tree = parse_python(prefix);
            assert_eq!(
                tree.live_root.text(ast::static_token_text),
                prefix,
                "lossless failed at prefix len {end}"
            );
        }
    }

    #[test]
    fn embedded_typeshed_contains_core_stubs_and_parses_cleanly() {
        let stubs = embedded_typeshed_stubs();
        assert!(stubs.len() >= 16);
        assert!(stubs.iter().any(|(name, _)| *name == "builtins.pyi"));
        assert!(stubs.iter().any(|(name, _)| *name == "os.pyi"));
        assert!(stubs.iter().any(|(name, _)| *name == "io.pyi"));
        assert!(stubs.iter().any(|(name, _)| *name == "asyncio.pyi"));
        for (name, src) in stubs {
            let tree = parse_python(src);
            assert_eq!(
                tree.live_root.text(ast::static_token_text),
                *src,
                "typeshed stub {name} lossless failed"
            );
            assert!(
                tree.diagnostics.is_empty(),
                "typeshed stub {name} had parse diagnostics: {:?}",
                tree.diagnostics
            );
        }
    }
}
