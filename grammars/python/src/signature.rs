use lignin_base::NodeId;
use lignin_db::signature::{Signature, SignatureImport, Tree};

fn parameters(tree: &Tree<'_>, n: NodeId) -> Vec<(String, String, u32)> {
    let mut params = Vec::new();
    for (id, local, tail) in tree.named_items(n, "ParamItem", "ParamName", "name") {
        let ty = tail.strip_prefix(&[":"]).map_or(String::new(), |v| {
            v.split(|s| matches!(*s, "=" | ","))
                .next()
                .unwrap_or_default()
                .concat()
        });
        params.push((id, ty, local));
    }
    params
}

pub(super) fn signatures(tree: &Tree<'_>, root: NodeId) -> Vec<Signature> {
    let mut rows = Vec::new();
    let mut properties = std::collections::BTreeSet::new();
    let mut static_methods = std::collections::BTreeSet::new();
    let mut todo = vec![(root, String::new())];
    while let Some((n, mut owner)) = todo.pop() {
        let Some(local) = tree.ids.local_of(n) else {
            continue;
        };
        let k = tree.kind(n);
        if matches!(k, "FromImportStmt" | "ImportName") {
            let tokens = tree.tokens(n);
            let alias = |t: &[&str]| t.windows(2).find(|p| p[0] == "as").map(|p| p[1].to_owned());
            if k == "FromImportStmt" {
                let module = tree.text(n, "module");
                let relative_level = tokens
                    .iter()
                    .skip(1)
                    .take_while(|t| matches!(**t, "." | "..."))
                    .map(|s| s.len())
                    .sum::<usize>()
                    .min(255) as u8;
                for child in tree.matching(n, "ImportAlias") {
                    let item = tree.text(child, "name");
                    let name = alias(&tree.tokens(child)).unwrap_or_else(|| item.clone());
                    rows.push(Signature {
                        local: local.0,
                        name,
                        import: Some(SignatureImport {
                            module: module.clone(),
                            relative_level,
                            item: Some(item),
                        }),
                        ..Default::default()
                    });
                }
                if tokens.contains(&"*") {
                    rows.push(Signature {
                        local: local.0,
                        name: String::new(),
                        import: Some(SignatureImport {
                            module,
                            relative_level,
                            item: None,
                        }),
                        ..Default::default()
                    });
                }
            } else {
                let module = tree.text(n, "name");
                let name = alias(&tokens).unwrap_or_else(|| module.clone());
                rows.push(Signature {
                    local: local.0,
                    name,
                    import: Some(SignatureImport {
                        module,
                        relative_level: 0,
                        item: None,
                    }),
                    ..Default::default()
                });
            }
            continue;
        } else if k == "DecoratedDef" {
            let decorators = tree.text(n, "decorators");
            if let Some(target) = tree.child(n, "target") {
                for def in tree.matching(target, "FuncDef") {
                    if decorators.contains("@property") {
                        properties.insert(def);
                    }
                    if decorators.contains("@staticmethod") {
                        static_methods.insert(def);
                    }
                }
            }
        } else if k == "ClassDef" {
            let name = tree.text(n, "name");

            let mut bases = Vec::new();
            let text = tree.text(n, "bases");
            bases.extend(
                text.trim_matches(['(', ')'])
                    .split(',')
                    .filter(|s| !s.is_empty() && !s.contains('='))
                    .map(str::to_owned),
            );
            let type_params = tree
                .child(n, "type-params")
                .map(|p| tree.bracket_parameters(p))
                .unwrap_or_default();
            owner = name.clone();
            rows.push(Signature {
                local: local.0,
                name,
                is_type: true,
                type_params,
                bases,
                ..Default::default()
            });
        } else if k == "FuncDef" {
            let mut params = Vec::new();
            if let Some(p) = tree.child(n, "params") {
                params.extend(parameters(tree, p));
            }
            if !owner.is_empty()
                && let Some(p) = params.first_mut()
                && matches!(p.0.as_str(), "self" | "cls")
            {
                p.1 = owner.clone();
            }
            let result = tree.text(n, "ret").trim_start_matches("->").to_string();
            let result = if !owner.is_empty()
                && matches!(result.trim_matches(['\'', '"']), "Self" | "typing.Self")
            {
                owner.clone()
            } else {
                result
            };
            let type_params = tree
                .child(n, "type-params")
                .map(|p| tree.bracket_parameters(p))
                .unwrap_or_default();
            rows.push(Signature {
                local: local.0,
                name: tree.text(n, "name"),
                owner: owner.clone(),
                is_property: properties.contains(&n),
                has_receiver_parameter: !owner.is_empty() && !static_methods.contains(&n),
                parameters: params,
                result,
                body: tree.body(n),
                type_params,
                ..Default::default()
            });
            continue;
        } else if !owner.is_empty() && k == "AssignStmt" {
            let tokens = tree.tokens(n);
            if let [field, op, tail @ ..] = tokens.as_slice()
                && matches!(*op, ":" | "=")
                && let Some(row) = rows.iter_mut().rev().find(|r| r.name == owner && r.is_type)
            {
                let mut annotation = if *op == ":" {
                    tail.split(|s| *s == "=")
                        .next()
                        .unwrap_or_default()
                        .concat()
                } else {
                    String::new()
                };
                if let Some(inner) = annotation
                    .strip_prefix("ClassVar[")
                    .or_else(|| annotation.strip_prefix("typing.ClassVar["))
                    .and_then(|s| s.strip_suffix(']'))
                {
                    annotation = inner.to_owned();
                    row.static_fields.push(local.0);
                } else if *op == "=" || tail.contains(&"=") {
                    row.static_fields.push(local.0);
                    if annotation.is_empty()
                        && let Some(end) = tail.iter().position(|&s| s == "(")
                    {
                        annotation = tail[..end].concat();
                    }
                }
                row.fields.push((field.to_string(), annotation, local.0));
            }
        }
        todo.extend(tree.children(n).rev().map(|child| (child, owner.clone())));
    }
    rows
}
