use std::collections::BTreeMap;

use lignin_grammar_ir::{
    CompiledNodeSchema, HighlightForm, HighlightRule, HighlightSelector as Select,
    HighlightStep as Step, compiled::CompiledHighlights,
};

use super::LowerError;

pub(super) fn lower(
    forms: &[HighlightForm],
    kinds: &BTreeMap<String, u16>,
    schemas: &[CompiledNodeSchema],
) -> Result<CompiledHighlights, LowerError> {
    let token = |name: &str| {
        kinds
            .get(name)
            .copied()
            .ok_or_else(|| LowerError::Highlight(format!("unknown token '{name}'")))
    };
    let node = |name: &str| {
        schemas
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| LowerError::Highlight(format!("unknown node '{name}'")))
    };
    let slot = |index| {
        u16::try_from(index).map_err(|_| LowerError::Highlight(format!("slot {index} exceeds u16")))
    };
    let step = |selector: &Select| {
        Ok(match selector {
            Select::Any => Step::Any,
            Select::Node(n) => Step::Node(node(n)?.syntax_kind),
            Select::First(n) => Step::First(node(n)?.syntax_kind),
            Select::Has(n, child) => Step::Has(node(n)?.syntax_kind, node(child)?.syntax_kind),
            Select::Field(n, f) => {
                let schema = node(n)?;
                let field = schema
                    .fields
                    .iter()
                    .find(|field| field.name == *f)
                    .ok_or_else(|| LowerError::Highlight(format!("unknown field '{n}.{f}'")))?;
                Step::Field(
                    schema.syntax_kind,
                    slot(field.slot_index)?,
                    field.sub_slot_index.map(slot).transpose()?,
                )
            }
        })
    };

    // First match wins, including explicit suppression. Resolve every name,
    // even in declarations shadowed by a dialect.
    let mut default = None;
    let mut tokens = vec![None; kinds.len() + 1];
    let mut rules = Vec::new();
    for form in forms {
        match form {
            HighlightForm::Default(role) => {
                default.get_or_insert(*role);
            }
            HighlightForm::Tokens(role, names) => {
                for name in names {
                    tokens[token(name)? as usize].get_or_insert(*role);
                }
            }
            HighlightForm::Rule {
                role,
                token: name,
                path,
            } => {
                rules.push(HighlightRule {
                    role: *role,
                    token: name.as_deref().map(token).transpose()?,
                    path: path.iter().map(step).collect::<Result<_, LowerError>>()?,
                });
            }
        }
    }
    tokens[0] = Some(None);
    Ok(CompiledHighlights {
        tokens: tokens
            .into_iter()
            .map(|role| role.or(default).flatten())
            .collect(),
        rules,
    })
}
