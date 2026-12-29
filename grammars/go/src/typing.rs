use crate::GoLanguage;
use lignin_base::NodeId;
use lignin_db::typing::{ExpressionSyntax, TypeSyntax, bracket_arguments, bracket_type};
use lignin_db::{
    signature::{Signature, Tree},
    typing::TypeLanguage,
};
use lignin_sem::WrapperKind;

impl TypeLanguage for GoLanguage {
    fn signatures(&self, tree: &Tree<'_>, root: NodeId) -> Vec<Signature> {
        crate::signature::signatures(tree, root)
    }
    fn parse_type<'a>(&self, text: &'a str) -> TypeSyntax<'a> {
        let text = text.trim();
        if let Some(inner) = text.strip_prefix('*') {
            return TypeSyntax::Wrapper(WrapperKind::Ptr, inner);
        }
        let (name, args) = bracket_type(text);
        TypeSyntax::Named(name, args)
    }

    fn expressions(&self) -> &'static ExpressionSyntax {
        &ExpressionSyntax {
            member_separator: ".",
            context_method: None,
            write_wrappers: &[
                "",
                "ExprList",
                "Expr",
                "ParenExpr",
                "NormalExpr",
                "SimpleOrExprTail",
            ],
            arguments_field: "op",
            index_kinds: &["IndexOrTypeArgsExpr", "IndexListExpr"],
            type_targets: &["NameExpr", "SelectorOrTypeAssertExpr"],
            index_target: "lhs",
            index_operand: "op",
            type_arguments: Some(bracket_arguments),
        }
    }

    fn resolves_as_index(
        &self,
        graph: &lignin_sem::ScopeGraph,
        r: &lignin_sem::Ref,
        cfg: &lignin_sem::ScopeLanguageConfig,
        generics: &std::collections::BTreeSet<lignin_base::CanonicalAstId>,
    ) -> bool {
        use lignin_sem::{EntityKind, Namespace, Resolution};
        let resolve = |namespace| graph.resolve_in_scope(r.scope, namespace, r.name, cfg, None);
        if matches!(resolve(Namespace::Type), Resolution::Exact(_)) {
            return false;
        }
        match resolve(Namespace::Value) {
            Resolution::Exact(id) => graph.decls.get(&id).is_some_and(|decl| {
                decl.meta.entity_kind != EntityKind::Type
                    && !generics.contains(&decl.canonical_ast_id)
            }),
            Resolution::Ambiguous(_) | Resolution::DynamicUnknown => true,
            Resolution::Unresolved | Resolution::PluginFault(_) => false,
        }
    }
}
