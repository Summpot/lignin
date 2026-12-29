use crate::PythonLanguage;
use lignin_base::NodeId;
use lignin_db::typing::{ExpressionSyntax, TypeSyntax, bracket_arguments, bracket_type};
use lignin_db::{
    signature::{Signature, Tree},
    typing::TypeLanguage,
};
use lignin_sem::WrapperKind;

impl TypeLanguage for PythonLanguage {
    fn signatures(&self, tree: &Tree<'_>, root: NodeId) -> Vec<Signature> {
        crate::signature::signatures(tree, root)
    }
    fn parse_type<'a>(&self, text: &'a str) -> TypeSyntax<'a> {
        let text = text.trim().trim_matches(['\'', '"']);
        if text.contains('|') {
            let alternatives = lignin_db::typing::split_outer(text, '|');
            match alternatives.as_slice() {
                ["None", other] | [other, "None"] => {
                    return TypeSyntax::Wrapper(WrapperKind::Optional, other);
                }
                [_, _, ..] => return TypeSyntax::Union(alternatives),
                _ => {}
            }
        }
        let (name, args) = bracket_type(text);
        match (name, args.as_slice()) {
            ("Optional" | "typing.Optional", [inner]) => {
                TypeSyntax::Wrapper(WrapperKind::Optional, inner)
            }
            ("Union" | "typing.Union", _) => TypeSyntax::Union(args),
            _ => TypeSyntax::Named(name, args),
        }
    }

    fn expressions(&self) -> &'static ExpressionSyntax {
        &ExpressionSyntax {
            member_separator: ".",
            context_method: Some("__enter__"),
            write_wrappers: &[
                "",
                "ExprList",
                "Expr",
                "ParenExpr",
                "ParenInner",
                "SimpleOrAssignStmtTail",
            ],
            arguments_field: "op",
            index_kinds: &["SubscriptExpr"],
            type_targets: &["NameExpr", "AttrExpr"],
            index_target: "lhs",
            index_operand: "op",
            type_arguments: Some(bracket_arguments),
        }
    }
}
