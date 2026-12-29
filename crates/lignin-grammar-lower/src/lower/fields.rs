//! Preserve the complete type and slot width of inline fields.
use super::*;
use CompiledSeqItem as Item;

fn field_item<'a>(
    mut item: &'a mut Item,
    field: &CompiledNodeField,
) -> Option<(&'a mut Item, bool)> {
    let mut optional = false;
    loop {
        item = match item {
            Item::Optional(inner) => {
                optional = true;
                inner
            }
            Item::Guard { item, .. } => item,
            Item::OptionalGroup { items, .. } => {
                optional = true;
                items.get_mut(field.sub_slot_index?)?
            }
            Item::Field { name, item } if *name == field.name => return Some((item, optional)),
            _ => return None,
        };
    }
}

fn rule_name(item: &Item) -> Option<&str> {
    match item {
        Item::Rule { name, .. } | Item::CallWithCtx { name, .. } => Some(name),
        Item::Guard { item, .. } => rule_name(item),
        _ => None,
    }
}

fn field_name(owner: &str, field: &CompiledNodeField, kinds: &BTreeMap<String, u16>) -> String {
    let mut name = owner.to_owned();
    for word in field.rust_name.split('_') {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            name.push(first.to_ascii_uppercase());
            name.push_str(chars.as_str());
        }
    }
    while kinds.contains_key(&name) {
        name.push_str("Field");
    }
    name
}

/// Alternatives made entirely of rules share a typed sum without an extra
/// parse event. A sequence or heterogeneous alternative needs a real node
/// so that every branch occupies exactly one slot in its parent.
pub(super) fn normalize(
    rules: &mut Vec<CompiledRule>,
    schemas: &mut Vec<CompiledNodeSchema>,
    next: &mut u16,
    kinds: &mut BTreeMap<String, u16>,
    tokens: &[CompiledToken],
) -> Result<(), LowerError> {
    let mut pos = 0;
    while pos < rules.len() {
        let rule = &mut rules[pos];
        pos += 1;
        let CompiledRuleBody::Sequence(items) = &mut rule.body else {
            continue;
        };
        let Some(schema) = schemas
            .iter_mut()
            .find(|s| s.syntax_kind == rule.syntax_kind)
        else {
            continue;
        };
        let mut generated = Vec::new();
        let mut groups = Vec::new();
        for field in &mut schema.fields {
            let idx = field.slot_index - usize::from(rule.layout_block.is_some());
            let Some((item, optional)) = items.get_mut(idx).and_then(|i| field_item(i, field))
            else {
                continue;
            };
            let mut variants = Vec::new();
            match item {
                Item::Alt(choices) => {
                    field.cardinality = if optional {
                        FieldCardinality::Optional
                    } else {
                        FieldCardinality::Required
                    };
                    if choices.iter().all(|c| {
                        matches!(
                            c,
                            Item::Token { .. } | Item::TokText { .. } | Item::Virtual { .. }
                        )
                    }) {
                        continue;
                    }
                    if choices.iter().all(|c| rule_name(c).is_some()) {
                        for branch in choices {
                            let name = rule_name(branch).unwrap().to_owned();
                            if !variants.contains(&name) {
                                variants.push(name);
                            }
                            field.ctx_mask |= describe_field(branch, tokens).3;
                        }
                        if variants.len() == 1 {
                            continue;
                        }
                    }
                }
                Item::Seq(items) if items.len() > 1 => {}
                _ => continue,
            }
            let name = field_name(&schema.name, field, kinds);
            let syntax_kind = *next;
            *next = next
                .checked_add(1)
                .ok_or_else(|| LowerError::Cover("too many field kinds".into()))?;
            kinds.insert(name.clone(), syntax_kind);
            field.cardinality = if optional {
                FieldCardinality::Optional
            } else {
                FieldCardinality::Required
            };
            field.type_name = name.clone();
            field.is_token = false;
            let mut fields = Vec::new();
            if variants.is_empty() {
                let inner = std::mem::replace(
                    item,
                    Item::Rule {
                        name: name.clone(),
                        syntax_kind,
                        required: !optional,
                    },
                );
                let body = match inner {
                    Item::Seq(items) => items,
                    other => vec![other],
                };
                for (i, child) in body.iter().enumerate() {
                    collect_schema_fields(child, i, tokens, &mut fields);
                }
                groups.push(CompiledRule {
                    param: rule.param.clone(),
                    cut_after: None,
                    symbol_scope: false,
                    binding_power: None,
                    name: name.clone(),
                    kind: CompiledRuleKind::Node,
                    syntax_kind,
                    is_list: false,
                    recover_until: Vec::new(),
                    recover_consume: false,
                    boundary_target: None,
                    boundary_anchor: Vec::new(),
                    layout_block: None,
                    contributes_interface: false,
                    ctx_params: rule.ctx_params.clone(),
                    validate_lhs: None,
                    cover_tables: Vec::new(),
                    soft_keyword: None,
                    is_ctx_reset: body.iter().any(item_resets_ctx),
                    ctx_hazard_mask: 0,
                    body: CompiledRuleBody::Sequence(body),
                });
            }
            generated.push(CompiledNodeSchema {
                name,
                syntax_kind,
                is_choice: !variants.is_empty(),
                fields,
                variants,
            });
        }
        rules.extend(groups);
        schemas.extend(generated);
    }
    Ok(())
}
