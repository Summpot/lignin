//! L2 语义驱动 Trait、只读构建上下文与数据驱动 `TableDrivenSemanticDriver`（规格 07 §2.1 & 09 §1.1）

use std::sync::Arc;

use lignin_base::{BoundaryId, CanonicalAstId, ConcurrentInterner, FileId, NodeId};
use lignin_std::{StaticScopeAction, StaticSemFactTables, StaticSyntaxLanguage, StaticTypingAction};
use lignin_syntax::{DecodedSlot, GreenSubtree, LocalAstIdMap};

use crate::scope::{
    BodyScopeGraph, BoundaryInterfaceSummary, DeclMeta, EdgeLabel, EntityKind, Namespace,
    RawModuleInterface, ScopeGraph, ScopeLanguageConfig, ScopeTag, UnresolvedAttrContribution,
    UnresolvedTypeHint, Visibility,
};

pub struct SemanticBuildCtx<'a> {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    pub ast_ids: &'a LocalAstIdMap,
    pub interner: &'a ConcurrentInterner,
}

pub trait StaticSemanticLanguage: StaticSyntaxLanguage {
    fn sem_fact_tables() -> &'static StaticSemFactTables;
    fn scope_config() -> &'static ScopeLanguageConfig;
}

pub trait SemanticDriver: Send + Sync + 'static {
    fn extract_module_interface(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        erased_skeleton: &GreenSubtree,
    ) -> RawModuleInterface;
    fn extract_boundary_summary(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        boundary: &GreenSubtree,
    ) -> Option<BoundaryInterfaceSummary>;
    fn build_body_scope_graph(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        boundary: &GreenSubtree,
    ) -> BodyScopeGraph;
    fn scope_config(&self) -> &ScopeLanguageConfig;
}

/// 统一数据驱动适配器：消费静态或动态 Arc<StaticSemFactTables>，零拷贝遍历 GreenArena，零 FFI 往返
pub struct TableDrivenSemanticDriver {
    pub tables: Arc<StaticSemFactTables>,
    pub scope_config: ScopeLanguageConfig,
}

impl TableDrivenSemanticDriver {
    pub fn new(tables: StaticSemFactTables, scope_config: ScopeLanguageConfig) -> Self {
        Self {
            tables: Arc::new(tables),
            scope_config,
        }
    }
}

fn token_text_at_slot(
    arena: &lignin_syntax::GreenArena,
    node: NodeId,
    slot_idx: usize,
) -> Option<&str> {
    let slot = arena.node_slots(node).get(slot_idx)?;
    match slot.decode() {
        DecodedSlot::LocalToken(tok_idx) => Some(arena.token_str(tok_idx, |_| None)),
        _ => None,
    }
}

fn parse_ns(s: &str) -> Namespace {
    match s {
        "Type" | "type" => Namespace::Type,
        "Package" | "package" => Namespace::Package,
        "Label" | "label" => Namespace::Label,
        _ => Namespace::Value,
    }
}

fn parse_entity_kind(s: &str) -> EntityKind {
    match s {
        "Module" | "module" => EntityKind::Module,
        "Type" | "type" => EntityKind::Type,
        _ => EntityKind::Value,
    }
}

fn parse_visibility(s: &str) -> Visibility {
    match s {
        "Private" | "private" => Visibility::Private,
        "Internal" | "internal" => Visibility::Internal,
        _ => Visibility::Public,
    }
}

fn parse_scope_tag(s: &str) -> ScopeTag {
    match s {
        "Module" | "module" => ScopeTag::Module,
        "Package" | "package" => ScopeTag::Package,
        "Function" | "function" => ScopeTag::Function,
        "Class" | "class" => ScopeTag::Class,
        "Comprehension" | "comprehension" => ScopeTag::Comprehension,
        "MemberScope" | "member" => ScopeTag::MemberScope,
        _ => ScopeTag::Block,
    }
}

impl SemanticDriver for TableDrivenSemanticDriver {
    fn extract_module_interface(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        erased_skeleton: &GreenSubtree,
    ) -> RawModuleInterface {
        let mut iface = RawModuleInterface::default();
        let arena = &erased_skeleton.arena;
        for (i, hdr) in arena.nodes.iter().enumerate() {
            let nid = NodeId(i as u32);
            // 记录所有 BoundaryStub 存根
            for slot in arena.node_slots(nid) {
                if let DecodedSlot::BoundaryStub(stub_idx) = slot.decode()
                    && let Some(stub) = arena.boundary_stubs.get(stub_idx as usize)
                {
                    iface.stub_boundaries.push(stub.boundary_id);
                }
            }
            // 应用静态 scope_rules 提取导出与导入
            for rule in self.tables.scope_rules {
                if rule.node_kind != hdr.kind {
                    continue;
                }
                match rule.action {
                    StaticScopeAction::Declare {
                        name_slot,
                        namespace,
                        entity_kind,
                        visibility,
                    } => {
                        if let Some(name) = token_text_at_slot(arena, nid, name_slot as usize)
                            && parse_visibility(visibility) == Visibility::Public
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            let sym = ctx.interner.intern(name);
                            let cid = CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local);
                            iface.exports.push((
                                sym,
                                parse_ns(namespace),
                                parse_entity_kind(entity_kind),
                                cid,
                            ));
                        }
                    }
                    StaticScopeAction::Export { name_slot } => {
                        if let Some(name) = token_text_at_slot(arena, nid, name_slot as usize)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            let sym = ctx.interner.intern(name);
                            let cid = CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local);
                            iface
                                .exports
                                .push((sym, Namespace::Value, EntityKind::Value, cid));
                        }
                    }
                    StaticScopeAction::Import { path_slot, is_star } => {
                        if let Some(path) = token_text_at_slot(arena, nid, path_slot as usize) {
                            let sym = ctx.interner.intern(path);
                            iface.imports.push((sym, if is_star { 1 } else { 0 }));
                        }
                    }
                    _ => {}
                }
            }
        }
        iface
    }

    fn extract_boundary_summary(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        boundary: &GreenSubtree,
    ) -> Option<BoundaryInterfaceSummary> {
        let arena = &boundary.arena;
        let mut contributions = Vec::new();
        for (i, hdr) in arena.nodes.iter().enumerate() {
            let nid = NodeId(i as u32);
            for rule in self.tables.typing_rules {
                if rule.node_kind != hdr.kind {
                    continue;
                }
                if let StaticTypingAction::SelfAttrWrite { attr_slot, .. } = rule.action
                    && let Some(attr) = token_text_at_slot(arena, nid, attr_slot as usize)
                    && let Some(local) = ctx.ast_ids.local_of(nid)
                {
                    contributions.push(UnresolvedAttrContribution {
                        attr_name: ctx.interner.intern(attr),
                        rhs_hint: UnresolvedTypeHint::Dynamic,
                        site: CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local),
                    });
                }
            }
        }
        if contributions.is_empty() {
            None
        } else {
            Some(BoundaryInterfaceSummary {
                contributions: contributions.into_boxed_slice(),
            })
        }
    }

    fn build_body_scope_graph(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        boundary: &GreenSubtree,
    ) -> BodyScopeGraph {
        let mut graph = ScopeGraph::new();
        let entry_port = graph.new_tagged_scope(ScopeTag::Function);
        let mut stub_entry_scopes = std::collections::BTreeMap::new();
        let mut has_self_attr_write = false;
        let arena = &boundary.arena;

        let mut stack: Vec<(NodeId, lignin_base::ScopeId)> = vec![(boundary.node, entry_port)];
        while let Some((nid, cur_scope)) = stack.pop() {
            let hdr = arena.nodes[nid.0 as usize];
            let mut node_scope = cur_scope;

            for rule in self.tables.scope_rules {
                if rule.node_kind != hdr.kind {
                    continue;
                }
                match rule.action {
                    StaticScopeAction::OpenScope { tag } => {
                        let inner = graph.new_tagged_scope(parse_scope_tag(tag));
                        graph.add_edge(inner, EdgeLabel::Lex, node_scope);
                        node_scope = inner;
                    }
                    StaticScopeAction::Declare {
                        name_slot,
                        namespace,
                        entity_kind,
                        visibility,
                    } => {
                        if let Some(name) = token_text_at_slot(arena, nid, name_slot as usize)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            let sym = ctx.interner.intern(name);
                            let cid = CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local);
                            graph.add_decl(
                                node_scope,
                                parse_ns(namespace),
                                sym,
                                cid,
                                DeclMeta {
                                    visibility: parse_visibility(visibility),
                                    entity_kind: parse_entity_kind(entity_kind),
                                    assoc_scope: None,
                                    type_term: None,
                                },
                            );
                        }
                    }
                    StaticScopeAction::Reference {
                        name_slot,
                        namespace,
                    } => {
                        if let Some(name) = token_text_at_slot(arena, nid, name_slot as usize)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            graph.add_ref(crate::scope::Ref {
                                scope: node_scope,
                                namespace: parse_ns(namespace),
                                name: ctx.interner.intern(name),
                                canonical_ast_id: CanonicalAstId::new(
                                    ctx.file_id,
                                    ctx.boundary_id,
                                    local,
                                ),
                            });
                        }
                    }
                    _ => {}
                }
            }

            for rule in self.tables.typing_rules {
                if rule.node_kind == hdr.kind
                    && matches!(rule.action, StaticTypingAction::SelfAttrWrite { .. })
                {
                    has_self_attr_write = true;
                }
            }

            for slot in arena.node_slots(nid).iter().rev() {
                match slot.decode() {
                    DecodedSlot::LocalNode(child) => stack.push((NodeId(child), node_scope)),
                    DecodedSlot::BoundaryStub(stub_idx) => {
                        if let Some(stub) = arena.boundary_stubs.get(stub_idx as usize) {
                            stub_entry_scopes.insert(stub.boundary_id, node_scope);
                        }
                    }
                    _ => {}
                }
            }
        }

        BodyScopeGraph {
            boundary_id: ctx.boundary_id,
            entry_port,
            graph,
            stub_entry_scopes,
            has_self_attr_write,
            local_imports: Box::new([]),
        }
    }

    fn scope_config(&self) -> &ScopeLanguageConfig {
        &self.scope_config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_std::{StaticScopeRule, StaticTypingRule};
    use lignin_syntax::{HostRuntime, TreeSink, TreeSinkConfig};

    #[test]
    fn table_driven_driver_extracts_decls_refs_and_sparse_summary() {
        static SCOPE_RULES: &[StaticScopeRule] = &[
            StaticScopeRule {
                name: "var_decl",
                node_kind: 10,
                action: StaticScopeAction::Declare {
                    name_slot: 0,
                    namespace: "Value",
                    entity_kind: "Value",
                    visibility: "Public",
                },
            },
            StaticScopeRule {
                name: "var_ref",
                node_kind: 11,
                action: StaticScopeAction::Reference {
                    name_slot: 0,
                    namespace: "Value",
                },
            },
        ];
        static TYPING_RULES: &[StaticTypingRule] = &[StaticTypingRule {
            name: "self_attr",
            node_kind: 12,
            action: StaticTypingAction::SelfAttrWrite {
                attr_slot: 0,
                rhs_slot: 1,
            },
        }];
        let tables = StaticSemFactTables {
            language_name: "test",
            trait_impls: &[],
            scope_rules: SCOPE_RULES,
            typing_rules: TYPING_RULES,
        };
        let drv = TableDrivenSemanticDriver::new(tables, ScopeLanguageConfig::python());

        let src = "xy";
        let mut rt = HostRuntime::new(0, 0);
        rt.start_node(1, false, 0);
        rt.start_node(10, false, 0);
        rt.push_token(20, 0, 1, true); // "x"
        rt.finish_node();
        rt.start_node(11, false, 0);
        rt.push_token(20, 0, 1, true); // "x"
        rt.finish_node();
        rt.start_node(12, false, 0);
        rt.push_token(20, 1, 1, true); // "y"
        rt.finish_node();
        rt.finish_node();
        let out = TreeSink::build(src, &rt.events, TreeSinkConfig::simple(|_| None));
        let interner = ConcurrentInterner::new();
        let ctx = SemanticBuildCtx {
            file_id: FileId(1),
            boundary_id: BoundaryId::ROOT,
            ast_ids: &out.ast_ids,
            interner: &interner,
        };

        let iface = drv.extract_module_interface(&ctx, &out.subtree);
        assert_eq!(iface.exports.len(), 1);
        let summary = drv.extract_boundary_summary(&ctx, &out.subtree);
        assert!(summary.is_some());
        assert_eq!(summary.unwrap().contributions.len(), 1);
        let body = drv.build_body_scope_graph(&ctx, &out.subtree);
        assert!(body.has_self_attr_write);
        assert_eq!(body.graph.decls.len(), 1);
        assert_eq!(body.graph.refs.len(), 1);
        let res = body.graph.resolve_ref(&body.graph.refs[0], drv.scope_config());
        assert!(matches!(res, crate::scope::Resolution::Exact(_)));
    }
}
