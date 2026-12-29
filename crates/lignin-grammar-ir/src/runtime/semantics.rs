//! One conversion for native JIT modules, cached grammars and Wasm language packs.
use crate::{CompiledGrammarIr, CompiledScopeAction, CompiledTypingAction};
use lignin_std::{
    OwnedScopeAction, OwnedScopeRule, OwnedSemFactTables, OwnedTraitImpl, OwnedTraitMethod,
    OwnedTypingAction, OwnedTypingRule,
};

impl CompiledGrammarIr {
    pub fn owned_semantics(&self) -> OwnedSemFactTables {
        OwnedSemFactTables {
            language_name: self.language_name.clone(),
            grammar_hash_hex: self.grammar_hash_hex.clone(),
            boundary_rules: self.sem_tables.boundary_rules.clone(),
            trait_impls: self
                .sem_tables
                .trait_impls
                .iter()
                .map(|ti| {
                    let schema = self
                        .node_schemas
                        .iter()
                        .find(|s| s.syntax_kind == ti.node_kind || s.name == ti.node_name);
                    OwnedTraitImpl {
                        trait_name: ti.trait_name.clone(),
                        node_name: ti.node_name.clone(),
                        node_kind: ti.node_kind,
                        methods: ti
                            .methods
                            .iter()
                            .map(|(m_name, m_expr)| {
                                let slot_index = m_expr
                                    .trim()
                                    .strip_prefix("(. self ")
                                    .and_then(|r| r.strip_suffix(')'))
                                    .map(str::trim)
                                    .and_then(|fname| {
                                        schema.and_then(|sc| {
                                            sc.fields
                                                .iter()
                                                .find(|f| f.name == fname || f.rust_name == fname)
                                                .map(|f| f.slot_index as u16)
                                        })
                                    });
                                OwnedTraitMethod {
                                    name: m_name.clone(),
                                    slot_index,
                                    expr: m_expr.clone(),
                                }
                            })
                            .collect(),
                    }
                })
                .collect(),
            scope_rules: self
                .sem_tables
                .scope_rules
                .iter()
                .map(|r| OwnedScopeRule {
                    name: r.name.clone(),
                    node_kind: r.node_kind,
                    action: match &r.action {
                        CompiledScopeAction::OpenScope { tag } => {
                            OwnedScopeAction::OpenScope { tag: tag.clone() }
                        }
                        CompiledScopeAction::Declare {
                            name_slot,
                            namespace,
                            entity_kind,
                            visibility,
                        } => OwnedScopeAction::Declare {
                            name_slot: *name_slot,
                            namespace: namespace.clone(),
                            entity_kind: entity_kind.clone(),
                            visibility: visibility.clone(),
                        },
                        CompiledScopeAction::Reference {
                            name_slot,
                            namespace,
                        } => OwnedScopeAction::Reference {
                            name_slot: *name_slot,
                            namespace: namespace.clone(),
                        },
                        CompiledScopeAction::Import { path_slot, is_star } => {
                            OwnedScopeAction::Import {
                                path_slot: *path_slot,
                                is_star: *is_star,
                            }
                        }
                        CompiledScopeAction::Export { name_slot } => OwnedScopeAction::Export {
                            name_slot: *name_slot,
                        },
                        CompiledScopeAction::MemberAccess {
                            recv_slot,
                            member_slot,
                        } => OwnedScopeAction::MemberAccess {
                            recv_slot: *recv_slot,
                            member_slot: *member_slot,
                        },
                        CompiledScopeAction::NarrowingGuard {
                            cond_slot,
                            body_slot,
                        } => OwnedScopeAction::NarrowingGuard {
                            cond_slot: *cond_slot,
                            body_slot: *body_slot,
                        },
                        CompiledScopeAction::NameJump { global } => {
                            OwnedScopeAction::NameJump { global: *global }
                        }
                    },
                })
                .collect(),
            typing_rules: self
                .sem_tables
                .typing_rules
                .iter()
                .map(|r| OwnedTypingRule {
                    name: r.name.clone(),
                    node_kind: r.node_kind,
                    action: match &r.action {
                        CompiledTypingAction::Literal { builtin } => OwnedTypingAction::Literal {
                            builtin: builtin.clone(),
                        },
                        CompiledTypingAction::Annotation { type_slot } => {
                            OwnedTypingAction::Annotation {
                                type_slot: *type_slot,
                            }
                        }
                        CompiledTypingAction::CallReturn { callee_slot } => {
                            OwnedTypingAction::CallReturn {
                                callee_slot: *callee_slot,
                            }
                        }
                        CompiledTypingAction::MemberType {
                            recv_slot,
                            member_slot,
                        } => OwnedTypingAction::MemberType {
                            recv_slot: *recv_slot,
                            member_slot: *member_slot,
                        },
                        CompiledTypingAction::AssignFlow { lhs_slot, rhs_slot } => {
                            OwnedTypingAction::AssignFlow {
                                lhs_slot: *lhs_slot,
                                rhs_slot: *rhs_slot,
                            }
                        }
                        CompiledTypingAction::SelfAttrWrite {
                            attr_slot,
                            rhs_slot,
                        } => OwnedTypingAction::SelfAttrWrite {
                            attr_slot: *attr_slot,
                            rhs_slot: *rhs_slot,
                        },
                    },
                })
                .collect(),
        }
    }
}
