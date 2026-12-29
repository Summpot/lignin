use lignin_base::NodeId;
use lignin_db::signature::{Signature, SignatureImport, Tree};

fn parameters(tree: &Tree<'_>, n: NodeId) -> Vec<(String, String, u32)> {
    let mut params = Vec::new();
    let mut first = 0;
    for (id, local, tail) in tree.named_items(n, "ParamItem", "ParamName", "name") {
        let ty = tail.concat();
        params.push((id, String::new(), local));
        if !ty.is_empty() {
            for row in &mut params[first..] {
                row.1 = ty.clone();
            }
            first = params.len();
        }
    }
    params
}

pub(super) fn signatures(tree: &Tree<'_>, root: NodeId) -> Vec<Signature> {
    let mut rows = Vec::new();
    let mut todo = vec![root];
    while let Some(n) = todo.pop() {
        let Some(local) = tree.ids.local_of(n) else {
            continue;
        };
        match tree.kind(n) {
            "ImportSpec" => {
                let tokens = tree.tokens(n);
                let module = tree.text(n, "path").trim_matches(['"', '`']).to_owned();
                let name = match tokens.as_slice() {
                    [".", _] => String::new(),
                    [id, _] => id.to_string(),
                    _ => module.rsplit('/').next().unwrap_or("").to_string(),
                };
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
            "TypeSpec" => {
                let name = tree.text(n, "name");
                let mut fields = Vec::new();
                let mut bases = Vec::new();
                for f in tree.matching(n, "FieldDecl") {
                    let tokens = tree.tokens(f);
                    let Some((&field, rem)) = tokens.split_first() else {
                        continue;
                    };
                    if field == "*" || rem.is_empty() || rem[0] == "." {
                        bases.push(tokens.concat());
                    }
                    if field != "*" && !rem.is_empty() && rem[0] != "." {
                        let mut last = 0;
                        while tokens.get(last + 1) == Some(&",") && last + 2 < tokens.len() {
                            last += 2;
                        }
                        let ty = tokens[last + 1..].concat();
                        if let Some(id) = tree.ids.local_of(f) {
                            for label in tokens[..=last].iter().step_by(2) {
                                fields.push((label.to_string(), ty.clone(), id.0));
                            }
                        }
                    }
                }
                let type_params = if tree.tokens(n).get(1) == Some(&"[") {
                    tree.bracket_parameters(n)
                } else {
                    Vec::new()
                };
                rows.push(Signature {
                    local: local.0,
                    name,
                    is_type: true,
                    type_params,
                    fields,
                    bases,
                    ..Default::default()
                });
            }
            "FuncDecl" => {
                let mut owner = String::new();
                let mut params = Vec::new();
                if let Some(receiver) = tree.child(n, "receiver") {
                    params = parameters(tree, receiver);
                    let raw = tree.tokens(receiver);
                    let ty = params.first().map_or_else(|| raw.concat(), |p| p.1.clone());
                    owner = ty
                        .trim_matches(['(', ')', '*'])
                        .split('[')
                        .next()
                        .unwrap_or("")
                        .to_string();
                }
                if let Some(p) = tree.child(n, "params") {
                    params.extend(parameters(tree, p));
                }
                let result = tree.text(n, "result");
                let type_params = tree
                    .child(n, "type-params")
                    .map(|p| tree.bracket_parameters(p))
                    .unwrap_or_default();
                rows.push(Signature {
                    local: local.0,
                    name: tree.text(n, "name"),
                    has_receiver_parameter: !owner.is_empty(),
                    owner,
                    parameters: params,
                    result,
                    body: tree.body(n),
                    type_params,
                    ..Default::default()
                });
            }
            _ => todo.extend(tree.children(n).rev()),
        }
    }
    rows
}
