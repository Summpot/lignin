//! Resolve semantic actions against the final schemas, including expanded
//! templates and synthetic Pratt operator nodes. Slot zero is a valid field.
use std::collections::BTreeMap;

use lignin_base::BoundaryRule;
use lignin_grammar_ir::{
    CompiledNodeSchema, CompiledScopeAction as Scope, CompiledScopeRule, CompiledSemTables,
    CompiledTraitImpl, CompiledTypingAction as Typing, CompiledTypingRule, SemanticEntry,
    SurfaceGrammarIr,
};

use super::LowerError;

pub(super) fn lower(
    ir: &SurfaceGrammarIr,
    schemas: &[CompiledNodeSchema],
) -> Result<CompiledSemTables, LowerError> {
    let by_name: BTreeMap<_, _> = schemas.iter().map(|s| (s.name.as_str(), s)).collect();
    let schema = |name: &str| {
        by_name
            .get(name)
            .copied()
            .ok_or_else(|| LowerError::Semantic(format!("unknown node `{name}`")))
    };
    let mut trait_impls = Vec::new();
    for imp in &ir.trait_impls {
        let target = schema(&imp.target_node)?;
        let invalid = |msg: &str| {
            LowerError::Semantic(format!("{} for {}: {msg}", imp.trait_name, imp.target_node))
        };
        let mut methods = std::collections::BTreeSet::new();
        for method in &imp.methods {
            if !methods.insert(method.name.as_str()) {
                return Err(invalid("duplicate trait method"));
            }
            if !matches!(imp.trait_name.as_str(), "FunctionDecl" | "Branch") {
                continue;
            }
            if !matches!(
                (imp.trait_name.as_str(), method.name.as_str()),
                ("FunctionDecl", "name" | "params" | "body")
                    | ("Branch", "condition" | "consequence" | "cases" | "else")
            ) {
                return Err(invalid(&format!("unknown method {}", method.name)));
            }
            let field = method
                .body_expr
                .strip_prefix("(. self ")
                .and_then(|s| s.strip_suffix(')'))
                .and_then(|name| {
                    target
                        .fields
                        .iter()
                        .find(|f| f.name == name || f.rust_name == name)
                })
                .ok_or_else(|| {
                    invalid(&format!(
                        "{} requires a field projection, found {}",
                        method.name, method.body_expr
                    ))
                })?;
            if method.name != "name" && field.is_token {
                return Err(invalid("expected a node projection"));
            }
        }
        let requires = |name: &str| {
            if methods.contains(name) {
                Ok(())
            } else {
                Err(invalid(&format!("missing method {name}")))
            }
        };
        match imp.trait_name.as_str() {
            "Branch" if methods.contains("cases") == methods.contains("consequence") => {
                return Err(invalid("expected exactly one of cases or consequence"));
            }
            "FunctionDecl" => {
                requires("name")?;
                requires("body")?;
            }
            _ => {}
        }
        trait_impls.push(CompiledTraitImpl {
            trait_name: imp.trait_name.clone(),
            node_name: imp.target_node.clone(),
            node_kind: schema(&imp.target_node)?.syntax_kind,
            methods: imp
                .methods
                .iter()
                .map(|m| (m.name.clone(), m.body_expr.clone()))
                .collect(),
        });
    }
    let mut boundary_rules = Vec::new();
    let mut scope_rules = Vec::new();
    for group in &ir.scopes {
        for entry in &group.entries {
            let node = schema(&entry.node)?;
            let slot = |name: &str| slot(node, name);
            let option = |key: &str, default: &str| {
                entry
                    .options
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| default.to_owned())
            };
            check_options(entry)?;
            let action = match (entry.action.as_str(), entry.args.as_slice()) {
                ("open-scope", [tag])
                    if matches!(
                        tag.as_str(),
                        "module"
                            | "package"
                            | "function"
                            | "class"
                            | "block"
                            | "comprehension"
                            | "member"
                    ) =>
                {
                    Scope::OpenScope { tag: tag.clone() }
                }
                ("declare", [name]) => Scope::Declare {
                    name_slot: slot(name)?,
                    namespace: option(":ns", "value"),
                    entity_kind: option(":kind", "value"),
                    visibility: option(":vis", "public"),
                },
                ("reference", [name]) => Scope::Reference {
                    name_slot: slot(name)?,
                    namespace: option(":ns", "value"),
                },
                ("import", [path]) => {
                    let path_slot = slot(path)?;
                    if option(":local", "false") == "true" {
                        boundary_rules.push(BoundaryRule::LocalImport {
                            kind: node.syntax_kind,
                            slot: path_slot,
                            relative: entry
                                .options
                                .get(":relative")
                                .map(|s| marker(s))
                                .transpose()?,
                        });
                    } else if entry.options.contains_key(":relative") {
                        return Err(invalid_action("scope", entry));
                    }
                    Scope::Import {
                        path_slot,
                        is_star: option(":star", "false") == "true",
                    }
                }
                ("export", [name]) => Scope::Export {
                    name_slot: slot(name)?,
                },
                ("member-access", [recv, member]) => Scope::MemberAccess {
                    recv_slot: slot(recv)?,
                    member_slot: slot(member)?,
                },
                ("name-jump", [kind]) if matches!(kind.as_str(), "global" | "nonlocal") => {
                    Scope::NameJump {
                        global: kind == "global",
                    }
                }
                ("narrowing-guard", [cond, body]) => Scope::NarrowingGuard {
                    cond_slot: slot(cond)?,
                    body_slot: slot(body)?,
                },
                _ => return Err(invalid_action("scope", entry)),
            };
            scope_rules.push(CompiledScopeRule {
                name: group.name.clone(),
                node_kind: node.syntax_kind,
                action,
            });
        }
    }
    let mut typing_rules = Vec::new();
    for group in &ir.typings {
        for entry in &group.entries {
            let node = schema(&entry.node)?;
            let slot = |name: &str| slot(node, name);
            if entry.action != "assign-flow" && !entry.options.is_empty() {
                return Err(invalid_action("typing", entry));
            }
            let action = match (entry.action.as_str(), entry.args.as_slice()) {
                ("literal", [builtin]) if !builtin.trim().is_empty() => Typing::Literal {
                    builtin: builtin.clone(),
                },
                ("annotation", [ty]) => Typing::Annotation {
                    type_slot: slot(ty)?,
                },
                ("call-return", [callee]) => Typing::CallReturn {
                    callee_slot: slot(callee)?,
                },
                ("member-type", [recv, member]) => Typing::MemberType {
                    recv_slot: slot(recv)?,
                    member_slot: slot(member)?,
                },
                ("assign-flow", [lhs, rhs]) => {
                    let lhs_slot = slot(lhs)?;
                    if !entry.options.is_empty() {
                        let (Some(receiver), Some(separator)) = (
                            entry.options.get(":receiver"),
                            entry.options.get(":separator"),
                        ) else {
                            return Err(invalid_action("typing", entry));
                        };
                        if entry.options.len() != 2 || receiver.is_empty() {
                            return Err(invalid_action("typing", entry));
                        }
                        boundary_rules.push(BoundaryRule::MemberWrite {
                            kind: node.syntax_kind,
                            slot: lhs_slot,
                            receiver: receiver.clone(),
                            separator: marker(separator)?,
                        });
                    }
                    Typing::AssignFlow {
                        lhs_slot,
                        rhs_slot: slot(rhs)?,
                    }
                }
                ("self-attr-write", [attr, rhs]) => Typing::SelfAttrWrite {
                    attr_slot: slot(attr)?,
                    rhs_slot: slot(rhs)?,
                },
                _ => return Err(invalid_action("typing", entry)),
            };
            typing_rules.push(CompiledTypingRule {
                name: group.name.clone(),
                node_kind: node.syntax_kind,
                action,
            });
        }
    }
    Ok(CompiledSemTables {
        boundary_rules,
        trait_impls,
        scope_rules,
        typing_rules,
    })
}

fn marker(text: &str) -> Result<char, LowerError> {
    text.parse::<char>().map_err(|_| {
        LowerError::Semantic(format!("expected a single boundary marker, got `{text}`"))
    })
}

fn slot(node: &CompiledNodeSchema, name: &str) -> Result<u16, LowerError> {
    let field = node
        .fields
        .iter()
        .find(|f| f.name == name)
        .ok_or_else(|| LowerError::Semantic(format!("unknown field `{}.{name}`", node.name)))?;
    field
        .slot_index
        .try_into()
        .map_err(|_| LowerError::Semantic(format!("slot out of range for `{}.{name}`", node.name)))
}

fn invalid_action(kind: &str, entry: &SemanticEntry) -> LowerError {
    LowerError::Semantic(format!(
        "invalid {kind} action or arguments for `{}` on `{}`",
        entry.action, entry.node
    ))
}

fn check_options(entry: &SemanticEntry) -> Result<(), LowerError> {
    for (key, value) in &entry.options {
        let valid = match (entry.action.as_str(), key.as_str()) {
            ("declare" | "reference", ":ns") => {
                matches!(value.as_str(), "value" | "type" | "package" | "label")
            }
            ("declare", ":kind") => matches!(value.as_str(), "value" | "type" | "module"),
            ("declare", ":vis") => matches!(value.as_str(), "public" | "internal" | "private"),
            ("import", ":star" | ":local") => matches!(value.as_str(), "true" | "false"),
            ("import", ":relative") => true,
            _ => false,
        };
        if !valid {
            return Err(LowerError::Semantic(format!(
                "invalid option `{key} {value}` for `{}`",
                entry.action
            )));
        }
    }
    Ok(())
}
