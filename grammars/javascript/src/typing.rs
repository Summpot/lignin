//! Named functions, classes and module bindings. Unannotated values stay dynamic.
use crate::Language;
use lignin_base::NodeId;
use lignin_db::signature::{Signature, SignatureImport, Tree};
use lignin_db::typing::{ExpressionSyntax, TypeLanguage, TypeSyntax};

impl TypeLanguage for Language {
    fn parse_type<'a>(&self, text: &'a str) -> TypeSyntax<'a> {
        TypeSyntax::Named(text.trim(), Vec::new())
    }

    fn expressions(&self) -> &'static ExpressionSyntax {
        &ExpressionSyntax {
            member_separator: ".",
            context_method: None,
            write_wrappers: &["", "ExprList", "Expr", "ParenExpr"],
            arguments_field: "op",
            index_kinds: &["IndexExpr"],
            type_targets: &["NameExpr", "MemberExpr"],
            index_target: "lhs",
            index_operand: "op",
            type_arguments: None,
        }
    }

    fn signatures(&self, tree: &Tree<'_>, root: NodeId) -> Vec<Signature> {
        let mut rows = Vec::new();
        let mut todo = vec![root];
        while let Some(node) = todo.pop() {
            let Some(local) = tree.ids.local_of(node).map(|id| id.0) else {
                continue;
            };
            match tree.kind(node) {
                "ImportDecl" => {
                    let path = tree.text(node, "path").trim_matches(['\'', '"']).to_owned();
                    for clause in tree.matching(node, "ImportClause") {
                        if let Some(id) = tree.ids.local_of(clause)
                            && let Some(&name) = tree.tokens(clause).first()
                            && !matches!(name, "{" | "*")
                        {
                            rows.push(Signature {
                                local: id.0,
                                name: name.into(),
                                import: Some(SignatureImport {
                                    module: path.clone(),
                                    relative_level: 0,
                                    item: Some("default".into()),
                                }),
                                ..Default::default()
                            });
                        }
                    }
                    for name in tree.matching(node, "ImportName") {
                        let Some(id) = tree.ids.local_of(name) else {
                            continue;
                        };
                        let words = tree.tokens(name);
                        let Some(binding) = words.last() else {
                            continue;
                        };
                        rows.push(Signature {
                            local: id.0,
                            name: binding.to_string(),
                            import: Some(SignatureImport {
                                module: path.clone(),
                                relative_level: 0,
                                item: Some(tree.text(name, "name")),
                            }),
                            ..Default::default()
                        });
                    }
                    for namespace in tree.matching(node, "NamespaceImport") {
                        rows.push(Signature {
                            local,
                            name: tree.text(namespace, "name"),
                            import: Some(SignatureImport {
                                module: path.clone(),
                                relative_level: 0,
                                item: None,
                            }),
                            ..Default::default()
                        });
                    }
                }
                "FuncDecl" => {
                    let parameters = tree
                        .child(node, "params")
                        .into_iter()
                        .flat_map(|params| tree.matching(params, "ParamName"))
                        .filter_map(|param| {
                            Some((
                                tree.text(param, "name"),
                                String::new(),
                                tree.ids.local_of(param)?.0,
                            ))
                        })
                        .collect();
                    rows.push(Signature {
                        local,
                        name: tree.text(node, "name"),
                        parameters,
                        body: tree.body(node),
                        ..Default::default()
                    });
                }
                "ClassDecl" => {
                    rows.push(Signature {
                        local,
                        name: tree.text(node, "name"),
                        is_type: true,
                        ..Default::default()
                    });
                }
                "Block" | "FunctionExpr" | "ArrowExpr" => {}
                _ => todo.extend(tree.children(node).rev()),
            }
        }
        rows
    }
}
