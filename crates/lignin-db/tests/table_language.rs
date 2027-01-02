use std::collections::BTreeMap;
use std::sync::Arc;

use lignin_base::{Digest32, LanguageKey, NodeId, RuleId};
use lignin_db::{
    LanguageBundle, ProjectLanguage, Workspace,
    signature::{Signature, Tree},
    typing::{ExpressionSyntax, TypeLanguage, TypeSyntax},
};
use lignin_ql::{ProjectionConfig, TableDrivenFactProjector};
use lignin_sem::{CfgSyntaxKinds, ScopeLanguageConfig, TableDrivenSemanticDriver};
use lignin_std::{
    OwnedSemFactTables, OwnedTraitImpl, RawToken, RewriteDriver, RewriteSyntax, SyntaxDriver,
    TemplateError, TemplateGreenArena, TemplateSigil, TokenText,
};
use lignin_syntax::{BoundaryReparseResult, BoundaryReuseCtx, LigninFileTree, ParseBoundaryState};

struct Frontend(Digest32);

impl RewriteDriver for Frontend {
    fn rewrite_syntax(&self) -> RewriteSyntax<'_> {
        RewriteSyntax::default()
    }
    fn raw_tokens(&self, _: &str) -> Vec<RawToken> {
        unreachable!()
    }
    fn static_token_text(&self, _: u16) -> Option<&str> {
        None
    }
}

impl SyntaxDriver for Frontend {
    fn digest(&self) -> Digest32 {
        self.0
    }
    fn parse_file(&self, _: &str, _: Option<&BoundaryReuseCtx>) -> LigninFileTree {
        unreachable!()
    }
    fn parse_boundary(&self, _: RuleId, _: &str, _: &ParseBoundaryState) -> BoundaryReparseResult {
        unreachable!()
    }
    fn parse_template_fragment(
        &self,
        _: RuleId,
        _: &str,
        _: Option<&TemplateSigil>,
    ) -> Result<TemplateGreenArena, TemplateError> {
        unreachable!()
    }
}

impl ProjectLanguage for Frontend {
    fn manifests(&self) -> &'static [&'static str] {
        &["project.test"]
    }
}

impl TypeLanguage for Frontend {
    fn signatures(&self, _: &Tree<'_>, _: NodeId) -> Vec<Signature> {
        unreachable!()
    }
    fn parse_type<'a>(&self, _: &'a str) -> TypeSyntax<'a> {
        unreachable!()
    }
    fn expressions(&self) -> &'static ExpressionSyntax {
        unreachable!()
    }
}

#[test]
fn table_languages_inherit_all_policies_only_for_the_same_grammar() {
    const HASH: Digest32 = Digest32([1; 32]);
    const OTHER: Digest32 = Digest32([2; 32]);
    let mut ws = Workspace::new();
    let syntax = Arc::new(Frontend(HASH));
    let tables = Arc::new(OwnedSemFactTables {
        language_name: "test".into(),
        grammar_hash_hex: format!("{HASH:x}"),
        ..Default::default()
    });
    let scope = ScopeLanguageConfig {
        ignored_binding: Some("_"),
        ..ScopeLanguageConfig::DEFAULT
    };
    let projection = ProjectionConfig {
        list_containers: &["Args"],
        ..Default::default()
    };
    let bundle = LanguageBundle {
        syntax: syntax.clone(),
        semantic: Some(Arc::new(TableDrivenSemanticDriver::new(
            tables.clone(),
            scope,
            TokenText::Dynamic(syntax.clone()),
        ))),
        facts: Some(Arc::new(TableDrivenFactProjector::from_owned(
            tables.clone(),
            syntax,
            BTreeMap::new(),
            projection,
        ))),
        cfg_kinds: CfgSyntaxKinds {
            block_kinds: vec![7],
            ..Default::default()
        },
        typing: Some(&Frontend(HASH)),
        project: &Frontend(HASH),
    };
    ws.register_language(LanguageKey::frontend("test"), &[], bundle)
        .unwrap();

    for (name, digest, grammar, inherits) in [
        ("native", HASH, HASH, true),
        ("pack", OTHER, HASH, true),
        ("unrelated", OTHER, OTHER, false),
    ] {
        let mut dynamic = (*tables).clone();
        dynamic.grammar_hash_hex = format!("{grammar:x}");
        if !inherits {
            dynamic.trait_impls.push(OwnedTraitImpl {
                trait_name: "Block".into(),
                node_name: "OtherBlock".into(),
                node_kind: 42,
                methods: vec![],
            });
        }
        let id = ws
            .register_table_language(
                LanguageKey::plugin(name),
                &[],
                Arc::new(Frontend(digest)),
                Arc::new(dynamic),
                BTreeMap::new(),
            )
            .unwrap();
        let lang = &ws.languages()[&id];
        let scope = lang.semantic.as_ref().unwrap().scope_config();
        let projection = lang.facts.as_ref().unwrap().projection_config();
        assert_eq!(scope.ignored_binding, inherits.then_some("_"), "{name}");
        assert_eq!(
            projection.list_containers,
            if inherits { &["Args"][..] } else { &[] },
            "{name}"
        );
        assert_eq!(
            lang.cfg_kinds.block_kinds,
            [if inherits { 7 } else { 42 }],
            "{name}"
        );
        assert_eq!(lang.typing.is_some(), inherits, "{name}");
        assert_eq!(
            lang.project.manifests(),
            if inherits { &["project.test"][..] } else { &[] },
            "{name}"
        );
    }
}
