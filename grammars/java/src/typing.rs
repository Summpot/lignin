//! Nominal declarations and method signatures from the interface tree.
use crate::JavaLanguage;
use lignin_base::NodeId;
use lignin_db::signature::{Signature, SignatureImport, Tree};
use lignin_db::typing::{ExpressionSyntax, TypeLanguage, TypeSyntax, split_outer};

impl TypeLanguage for JavaLanguage {
    fn parse_type<'a>(&self, text: &'a str) -> TypeSyntax<'a> {
        let text = text.trim();
        if let Some((base, tail)) = text.split_once('<')
            && let Some(args) = tail.strip_suffix('>')
        {
            TypeSyntax::Named(base.trim(), split_outer(args, ','))
        } else {
            TypeSyntax::Named(text, Vec::new())
        }
    }

    fn expressions(&self) -> &'static ExpressionSyntax {
        &ExpressionSyntax {
            member_separator: ".",
            context_method: None,
            write_wrappers: &["", "Expr", "ParenExpr"],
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
        let mut todo = vec![(root, None::<usize>)];
        while let Some((node, mut owner)) = todo.pop() {
            let Some(local) = tree.ids.local_of(node).map(|id| id.0) else {
                continue;
            };
            match tree.kind(node) {
                "ImportDecl" => {
                    let tokens = tree.tokens(node);
                    if tokens.contains(&"static") {
                        continue;
                    }
                    let mut path = tree.text(node, "path");
                    let mut name = String::new();
                    if tokens.contains(&"*") {
                        path.push_str(".*");
                    } else if let Some((_, last)) = path.rsplit_once('.') {
                        name = last.into();
                    }
                    rows.push(Signature {
                        local,
                        import: Some(SignatureImport {
                            module: path,
                            relative_level: 0,
                            item: (!name.is_empty()).then(|| name.clone()),
                        }),
                        name,
                        ..Default::default()
                    });
                    continue;
                }
                "ClassDecl" | "InterfaceDecl" | "RecordDecl" | "EnumDecl" | "AnnotationDecl" => {
                    let base = tree.text(node, "base");
                    owner = Some(rows.len());
                    rows.push(Signature {
                        local,
                        name: tree.text(node, "name"),
                        is_type: true,
                        bases: if base.is_empty() {
                            Vec::new()
                        } else {
                            vec![base]
                        },
                        type_params: type_parameters(tree, node),
                        fields: parameters(tree, node),
                        ..Default::default()
                    });
                }
                "TypedDecl" => {
                    let Some(member) = tree.child(node, "member") else {
                        continue;
                    };
                    let ty = tree.text(node, "type");
                    if tree.kind(member) == "MethodDecl" {
                        let Some(id) = tree.ids.local_of(member) else {
                            continue;
                        };
                        rows.push(Signature {
                            local: id.0,
                            name: tree.text(member, "name"),
                            owner: owner.map(|i| rows[i].name.clone()).unwrap_or_default(),
                            parameters: parameters(tree, member),
                            type_params: type_parameters(tree, node),
                            result: ty,
                            body: tree.body(member),
                            ..Default::default()
                        });
                    } else if let Some(owner) = owner {
                        for variable in tree.matching(member, "Variable") {
                            if let Some(id) = tree.ids.local_of(variable) {
                                rows[owner].fields.push((
                                    tree.text(variable, "name"),
                                    ty.clone(),
                                    id.0,
                                ));
                            }
                        }
                    }
                    continue;
                }
                "ConstructorDecl" => {
                    let name = tree.text(node, "name");
                    rows.push(Signature {
                        local,
                        result: name.clone(),
                        owner: name.clone(),
                        name,
                        parameters: parameters(tree, node),
                        body: tree.body(node),
                        ..Default::default()
                    });
                    continue;
                }
                "Block" => continue,
                _ => {}
            }
            todo.extend(tree.children(node).rev().map(|child| (child, owner)));
        }
        rows
    }
}

fn type_parameters(tree: &Tree<'_>, node: NodeId) -> Vec<(String, u32)> {
    tree.children(node)
        .filter(|&child| tree.kind(child) == "TypeParams")
        .flat_map(|params| tree.matching(params, "TypeParam"))
        .filter_map(|param| Some((tree.text(param, "name"), tree.ids.local_of(param)?.0)))
        .collect()
}

fn parameters(tree: &Tree<'_>, node: NodeId) -> Vec<(String, String, u32)> {
    let Some(params) = tree.child(node, "params") else {
        return Vec::new();
    };
    tree.matching(params, "Param")
        .into_iter()
        .filter_map(|param| {
            Some((
                tree.text(param, "name"),
                tree.text(param, "type"),
                tree.ids.local_of(param)?.0,
            ))
        })
        .collect()
}

#[test]
fn nested_arguments_stay_grouped() {
    assert_eq!(
        JavaLanguage.parse_type("Map<Key<A,B>, Item>"),
        TypeSyntax::Named("Map", vec!["Key<A,B>", "Item"])
    );
}
