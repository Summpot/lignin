//! Rust signatures from the interface tree. Macro expansion and type
//! inference inside function bodies are outside the signature pass.
use crate::{RustLanguage, semantic::use_import};
use lignin_base::NodeId;
use lignin_db::signature::{Signature, SignatureImport, Tree};
use lignin_db::typing::{ExpressionSyntax, TypeLanguage, TypeSyntax, split_outer};
use lignin_sem::WrapperKind;

impl TypeLanguage for RustLanguage {
    fn parse_type<'a>(&self, text: &'a str) -> TypeSyntax<'a> {
        let text = text.trim();
        if let Some(inner) = text.strip_prefix('&') {
            let mut inner = inner.trim_start();
            if inner.starts_with('\'') {
                inner = inner
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, t)| t.trim_start());
            }
            return TypeSyntax::Wrapper(
                WrapperKind::Ref,
                inner.strip_prefix("mut ").unwrap_or(inner).trim(),
            );
        }
        if let Some(inner) = text
            .strip_prefix("*const ")
            .or_else(|| text.strip_prefix("*mut "))
        {
            return TypeSyntax::Wrapper(WrapperKind::Ptr, inner.trim());
        }
        let (base, args) = if let Some((base, tail)) = text.split_once('<')
            && let Some(args) = tail.strip_suffix('>')
        {
            (base.trim(), split_outer(args, ','))
        } else {
            (text, Vec::new())
        };
        TypeSyntax::Named(base.rsplit("::").next().unwrap_or(base), args)
    }

    fn expressions(&self) -> &'static ExpressionSyntax {
        &ExpressionSyntax {
            member_separator: ".",
            write_wrappers: &["", "Expr", "Argument", "BorrowExpr"],
            arguments_field: "op",
            index_kinds: &["IndexExpr"],
            type_targets: &["NameExpr", "FieldExpr", "PathExpr"],
            index_target: "lhs",
            index_operand: "op",
            context_method: None,
            type_arguments: None,
        }
    }

    fn signatures(&self, tree: &Tree<'_>, root: NodeId) -> Vec<Signature> {
        let mut rows = Vec::new();
        let mut todo = vec![(root, String::new())];
        while let Some((node, mut owner)) = todo.pop() {
            let Some(local) = tree.ids.local_of(node).map(|id| id.0) else {
                continue;
            };
            match tree.kind(node) {
                "UseItem" => {
                    let Some(path) = tree.child(node, "tree") else {
                        continue;
                    };
                    let Some(import) = use_import(&tree.tokens(path)) else {
                        continue;
                    };
                    let mut add = |item: Option<String>, name| {
                        rows.push(Signature {
                            local,
                            name,
                            import: Some(SignatureImport {
                                module: import.module.clone(),
                                relative_level: 0,
                                item,
                            }),
                            ..Default::default()
                        })
                    };
                    if import.star {
                        add(None, String::new());
                    }
                    for (item, name) in import.names {
                        add(Some(item), name);
                    }
                    continue;
                }
                "StructItem" | "EnumItem" | "TraitItem" | "TypeItem" => {
                    let name = tree.text(node, "name");
                    let mut fields = Vec::new();
                    if tree.kind(node) == "StructItem" {
                        for field in tree.matching(node, "StructField") {
                            if let Some(id) = tree.ids.local_of(field) {
                                fields.push((
                                    tree.text(field, "name"),
                                    annotation(tree, field, "type"),
                                    id.0,
                                ));
                            }
                        }
                    }
                    rows.push(Signature {
                        local,
                        name: name.clone(),
                        fields,
                        is_type: true,
                        type_params: type_parameters(tree, node),
                        ..Default::default()
                    });
                    if tree.kind(node) != "TraitItem" {
                        continue;
                    }
                    owner = name;
                }
                "ImplItem" => {
                    let ty = if tree.child(node, "target").is_some() {
                        "target"
                    } else {
                        "type"
                    };
                    let text = annotation(tree, node, ty);
                    if let TypeSyntax::Named(base, _) = self.parse_type(&text) {
                        owner = base.into();
                    }
                }
                "FunctionItem" => {
                    let mut parameters = Vec::new();
                    let mut receiver = false;
                    if let Some(params) = tree.child(node, "params") {
                        for param in tree.matching(params, "Param") {
                            let Some(value) = tree.child(param, "value") else {
                                continue;
                            };
                            let Some(id) = tree.ids.local_of(value) else {
                                continue;
                            };
                            let name = tree.text(value, "name");
                            let ty = if name == "self" {
                                receiver = true;
                                owner.clone()
                            } else {
                                annotation(tree, value, "type")
                            };
                            parameters.push((name, ty, id.0));
                        }
                    }
                    let mut result = annotation(tree, node, "result");
                    if result == "Self" {
                        result.clone_from(&owner);
                    }
                    rows.push(Signature {
                        local,
                        name: tree.text(node, "name"),
                        owner,
                        has_receiver_parameter: receiver,
                        parameters,
                        type_params: type_parameters(tree, node),
                        result,
                        body: tree.body(node),
                        ..Default::default()
                    });
                    continue;
                }
                "ModuleItem" | "MacroDefinition" | "Attribute" => continue,
                _ => {}
            }
            todo.extend(
                tree.children(node)
                    .rev()
                    .map(|child| (child, owner.clone())),
            );
        }
        rows
    }
}

fn type_parameters(tree: &Tree<'_>, node: NodeId) -> Vec<(String, u32)> {
    let Some(params) = tree.child(node, "generics") else {
        return vec![];
    };
    tree.matching(params, "GenericParam")
        .into_iter()
        .filter_map(|param| Some((tree.text(param, "name"), tree.ids.local_of(param)?.0)))
        .collect()
}

fn annotation(tree: &Tree<'_>, node: NodeId, field: &str) -> String {
    let Some(value) = tree.child(node, field) else {
        return String::new();
    };
    let mut text = String::new();
    for token in tree.tokens(value) {
        if text.is_empty() && matches!(token, "->" | "for" | ":") {
            continue;
        }
        text.push_str(token);
        if matches!(token, "mut" | "const") || token.starts_with('\'') {
            text.push(' ');
        }
    }
    text
}

#[test]
fn distinguishes_references_raw_pointers_and_nested_generic_arguments() {
    assert_eq!(
        RustLanguage.parse_type("&'a mut Foo<T>"),
        TypeSyntax::Wrapper(WrapperKind::Ref, "Foo<T>")
    );
    assert_eq!(
        RustLanguage.parse_type("*const Foo"),
        TypeSyntax::Wrapper(WrapperKind::Ptr, "Foo")
    );
    assert_eq!(
        RustLanguage.parse_type("core::result::Result<Pair<A, B>, E>"),
        TypeSyntax::Named("Result", vec!["Pair<A, B>", "E"])
    );
}
