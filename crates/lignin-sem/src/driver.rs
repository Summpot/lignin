//! L2 语义驱动 Trait、只读构建上下文与数据驱动 `TableDrivenSemanticDriver`（规格 04 §2, §5 & 07 §2.1 & 09 §1.1）

use std::collections::BTreeMap;
use std::sync::Arc;

use lignin_base::{BoundaryId, CanonicalAstId, ConcurrentInterner, FileId, NodeId, ScopeId, SymbolId};
use lignin_std::{StaticScopeAction, StaticSemFactTables, StaticSyntaxLanguage, StaticTypingAction};
use lignin_syntax::{DecodedSlot, GreenArena, GreenSubtree, LocalAstIdMap, RawImportSpec};
use smallvec::SmallVec;

use crate::scope::{
    BodyScopeGraph, BoundaryInterfaceSummary, BuiltinTypeKind, DeclMeta, EdgeLabel, EntityKind,
    ModuleInterfaceGraph, Namespace, RawModuleInterface, Ref, ScopeGraph, ScopeLanguageConfig,
    ScopeTag, UnresolvedAttrContribution, UnresolvedTypeHint, Visibility,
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

    fn build_module_interface_graph(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        erased_skeleton: &GreenSubtree,
    ) -> ModuleInterfaceGraph {
        let raw = self.extract_module_interface(ctx, erased_skeleton);
        let mut g = ScopeGraph::new();
        let root_scope = g.new_tagged_scope(if self.scope_config().language_name == "go" {
            ScopeTag::Package
        } else {
            ScopeTag::Module
        });
        let export_scope = g.new_tagged_scope(ScopeTag::Module);
        g.add_edge(root_scope, EdgeLabel::Exp, export_scope);
        for (sym, ns, ek, cid) in raw.exports {
            let assoc = if ek == EntityKind::Type {
                Some(g.new_tagged_scope(ScopeTag::MemberScope))
            } else {
                None
            };
            let meta = DeclMeta {
                visibility: Visibility::Public,
                entity_kind: ek,
                assoc_scope: assoc,
                type_term: None,
            };
            g.add_decl(root_scope, ns, sym, cid, meta.clone());
            g.add_decl(export_scope, ns, sym, cid, meta);
        }
        let mut stub_entry_scopes = BTreeMap::new();
        for bid in raw.stub_boundaries {
            stub_entry_scopes.insert(bid, root_scope);
        }
        let interface_digest = g.compute_digest();
        ModuleInterfaceGraph {
            root_scope,
            export_scope,
            graph: g,
            stub_entry_scopes,
            interface_digest,
        }
    }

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
    pub static_token_text: fn(u16) -> Option<&'static str>,
}

impl TableDrivenSemanticDriver {
    pub fn new(tables: StaticSemFactTables, scope_config: ScopeLanguageConfig) -> Self {
        Self {
            tables: Arc::new(tables),
            scope_config,
            static_token_text: |_| None,
        }
    }

    pub fn with_static_token_text(
        mut self,
        static_token_text: fn(u16) -> Option<&'static str>,
    ) -> Self {
        self.static_token_text = static_token_text;
        self
    }
}

/// 从节点指定槽位提取文本（支持静态 Token、动态 Token 以及复合子节点如 `DottedName`/`ImportSpec`）
fn text_at_slot(
    arena: &GreenArena,
    node: NodeId,
    slot_idx: usize,
    static_text: fn(u16) -> Option<&'static str>,
) -> Option<String> {
    let slot = arena.node_slots(node).get(slot_idx)?;
    match slot.decode() {
        DecodedSlot::LocalToken(tok_idx) => {
            let s = arena.token_str(tok_idx, static_text).trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        }
        DecodedSlot::LocalNode(child_idx) => {
            let mut buf = String::new();
            arena.write_node_text(NodeId(child_idx), &mut buf, &static_text);
            let trimmed = buf.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => None,
    }
}

fn strip_quotes(s: &str) -> &str {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"'))
            || (t.starts_with('\'') && t.ends_with('\''))
            || (t.starts_with('`') && t.ends_with('`')))
    {
        &t[1..t.len() - 1]
    } else {
        t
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

/// 根据 RHS 文本与参数表推导 Layer 2a 纯局部未决议类型提示（规格 04 §5）
fn classify_rhs_hint(
    rhs_text: &str,
    param_names: &[String],
    annotation_text: Option<&str>,
    interner: &ConcurrentInterner,
) -> UnresolvedTypeHint {
    if let Some(ann) = annotation_text {
        let a = ann.trim();
        if !a.is_empty() {
            return UnresolvedTypeHint::ExplicitAnnotation(a.into());
        }
    }
    let t = rhs_text.trim();
    if t.is_empty() {
        return UnresolvedTypeHint::Dynamic;
    }
    // 1. 匹配函数形参
    if let Some(pos) = param_names.iter().position(|p| p == t) {
        return UnresolvedTypeHint::ParamRef(pos as u16);
    }
    // 2. 内建字面量
    match t {
        "True" | "False" | "true" | "false" => {
            return UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Bool);
        }
        "None" | "nil" => {
            return UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::None);
        }
        _ => {}
    }
    if t.starts_with("b\"") || t.starts_with("b'") || t.starts_with("B\"") || t.starts_with("B'") {
        return UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Bytes);
    }
    if t.starts_with('"') || t.starts_with('\'') || t.starts_with('`') {
        return UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Str);
    }
    let num_candidate = t.strip_prefix('-').unwrap_or(t);
    if !num_candidate.is_empty() && num_candidate.bytes().all(|b| b.is_ascii_digit() || b == b'_') {
        return UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Int);
    }
    if !num_candidate.is_empty()
        && num_candidate.contains('.')
        && num_candidate
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.' || b == b'_' || b == b'e' || b == b'E')
    {
        return UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Float);
    }
    // 3. 构造器调用路径，如 `Repo(...)`、`pkg.User(...)`
    if let Some(paren_pos) = t.find('(') {
        let callee = t[..paren_pos].trim();
        if !callee.is_empty()
            && callee
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
        {
            let mut segs: SmallVec<[SymbolId; 4]> = SmallVec::new();
            for seg in callee.split('.') {
                if !seg.is_empty() {
                    segs.push(interner.intern(seg));
                }
            }
            if !segs.is_empty() {
                return UnresolvedTypeHint::UnresolvedCtorPath(segs);
            }
        }
    }
    UnresolvedTypeHint::Dynamic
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
            for slot in arena.node_slots(nid) {
                if let DecodedSlot::BoundaryStub(stub_idx) = slot.decode()
                    && let Some(stub) = arena.boundary_stubs.get(stub_idx as usize)
                {
                    iface.stub_boundaries.push(stub.boundary_id);
                }
            }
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
                        if let Some(name) =
                            text_at_slot(arena, nid, name_slot as usize, self.static_token_text)
                            && parse_visibility(visibility) == Visibility::Public
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            let sym = ctx.interner.intern(&name);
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
                        if let Some(name) =
                            text_at_slot(arena, nid, name_slot as usize, self.static_token_text)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            let sym = ctx.interner.intern(&name);
                            let cid = CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local);
                            iface
                                .exports
                                .push((sym, Namespace::Value, EntityKind::Value, cid));
                        }
                    }
                    StaticScopeAction::Import { path_slot, is_star } => {
                        if let Some(path) =
                            text_at_slot(arena, nid, path_slot as usize, self.static_token_text)
                        {
                            let clean = strip_quotes(&path);
                            if !clean.is_empty() {
                                let sym = ctx.interner.intern(clean);
                                iface.imports.push((sym, if is_star { 1 } else { 0 }));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        iface
    }

    fn build_module_interface_graph(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        erased_skeleton: &GreenSubtree,
    ) -> ModuleInterfaceGraph {
        let mut graph = ScopeGraph::new();
        let is_go = self.scope_config.language_name == "go";
        let is_python = self.scope_config.language_name == "python";
        let root_scope = graph.new_tagged_scope(if is_go {
            ScopeTag::Package
        } else {
            ScopeTag::Module
        });
        let export_scope = graph.new_tagged_scope(ScopeTag::Module);
        graph.add_edge(root_scope, EdgeLabel::Exp, export_scope);
        if is_go {
            let uni = graph.populate_go_universe(ctx.interner);
            graph.add_edge(root_scope, EdgeLabel::Universe, uni);
        } else if is_python {
            let bi = graph.populate_python_builtins(ctx.interner);
            graph.add_edge(root_scope, EdgeLabel::Builtin, bi);
        }

        let mut stub_entry_scopes = BTreeMap::new();
        let arena = &erased_skeleton.arena;
        let mut stack: Vec<(NodeId, ScopeId)> = vec![(erased_skeleton.node, root_scope)];
        while let Some((nid, cur_scope)) = stack.pop() {
            let hdr = arena.nodes[nid.0 as usize];
            let mut node_scope = cur_scope;

            for rule in self.tables.scope_rules {
                if rule.node_kind != hdr.kind {
                    continue;
                }
                match rule.action {
                    StaticScopeAction::OpenScope { tag } => {
                        let st = parse_scope_tag(tag);
                        let inner = graph.new_tagged_scope(st);
                        let edge = if is_python && st == ScopeTag::Class {
                            EdgeLabel::ClassLex
                        } else {
                            EdgeLabel::Lex
                        };
                        graph.add_edge(inner, edge, node_scope);
                        node_scope = inner;
                    }
                    StaticScopeAction::Declare {
                        name_slot,
                        namespace,
                        entity_kind,
                        visibility,
                    } => {
                        if let Some(name) =
                            text_at_slot(arena, nid, name_slot as usize, self.static_token_text)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            let sym = ctx.interner.intern(&name);
                            let cid = CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local);
                            let ek = parse_entity_kind(entity_kind);
                            let vis = parse_visibility(visibility);
                            let ns = parse_ns(namespace);
                            let assoc = if ek == EntityKind::Type {
                                Some(graph.new_tagged_scope(ScopeTag::MemberScope))
                            } else {
                                None
                            };
                            let meta = DeclMeta {
                                visibility: vis,
                                entity_kind: ek,
                                assoc_scope: assoc,
                                type_term: None,
                            };
                            graph.add_decl(node_scope, ns, sym, cid, meta.clone());
                            if vis == Visibility::Public && node_scope == root_scope {
                                graph.add_decl(export_scope, ns, sym, cid, meta);
                            }
                        }
                    }
                    StaticScopeAction::Export { name_slot } => {
                        if let Some(name) =
                            text_at_slot(arena, nid, name_slot as usize, self.static_token_text)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            let sym = ctx.interner.intern(&name);
                            let cid = CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local);
                            let meta = DeclMeta {
                                visibility: Visibility::Public,
                                entity_kind: EntityKind::Value,
                                assoc_scope: None,
                                type_term: None,
                            };
                            graph.add_decl(node_scope, Namespace::Value, sym, cid, meta.clone());
                            graph.add_decl(export_scope, Namespace::Value, sym, cid, meta);
                        }
                    }
                    StaticScopeAction::Import { path_slot, is_star } => {
                        if let Some(path) =
                            text_at_slot(arena, nid, path_slot as usize, self.static_token_text)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            let clean = strip_quotes(&path);
                            if !clean.is_empty() {
                                let imp_scope = graph.new_tagged_scope(ScopeTag::Module);
                                let edge = if is_star {
                                    EdgeLabel::StarImp
                                } else {
                                    EdgeLabel::Imp
                                };
                                graph.add_edge(node_scope, edge, imp_scope);
                                let mod_name = clean.rsplit(['/', '.']).next().unwrap_or(clean);
                                let cid = CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local);
                                graph.add_decl(
                                    node_scope,
                                    Namespace::Package,
                                    ctx.interner.intern(mod_name),
                                    cid,
                                    DeclMeta {
                                        visibility: Visibility::Private,
                                        entity_kind: EntityKind::Module,
                                        assoc_scope: Some(imp_scope),
                                        type_term: None,
                                    },
                                );
                            }
                        }
                    }
                    _ => {}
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

        let interface_digest = graph.compute_digest();
        ModuleInterfaceGraph {
            root_scope,
            export_scope,
            graph,
            stub_entry_scopes,
            interface_digest,
        }
    }

    fn extract_boundary_summary(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        boundary: &GreenSubtree,
    ) -> Option<BoundaryInterfaceSummary> {
        let arena = &boundary.arena;
        // 收集当前边界内声明的参数名（用于识别 `ParamRef(i)`）
        let mut param_names: Vec<String> = Vec::new();
        for ti in self.tables.trait_impls {
            if ti.trait_name == "ParamDecl" {
                for (i, hdr) in arena.nodes.iter().enumerate() {
                    if hdr.kind == ti.node_kind {
                        let slot = ti
                            .methods
                            .iter()
                            .find(|m| m.name == "name")
                            .and_then(|m| m.slot_index)
                            .unwrap_or(0);
                        if let Some(pn) =
                            text_at_slot(arena, NodeId(i as u32), slot as usize, self.static_token_text)
                        {
                            param_names.push(pn);
                        }
                    }
                }
            }
        }

        let mut contributions = Vec::new();
        for (i, hdr) in arena.nodes.iter().enumerate() {
            let nid = NodeId(i as u32);
            for rule in self.tables.typing_rules {
                if rule.node_kind != hdr.kind {
                    continue;
                }
                if let StaticTypingAction::SelfAttrWrite { attr_slot, rhs_slot } = rule.action
                    && let Some(attr) =
                        text_at_slot(arena, nid, attr_slot as usize, self.static_token_text)
                    && let Some(local) = ctx.ast_ids.local_of(nid)
                {
                    let rhs_txt = text_at_slot(arena, nid, rhs_slot as usize, self.static_token_text)
                        .unwrap_or_default();
                    let ann_txt = self.tables.typing_rules.iter().find_map(|tr| {
                        if tr.node_kind == hdr.kind
                            && let StaticTypingAction::Annotation { type_slot } = tr.action
                        {
                            text_at_slot(arena, nid, type_slot as usize, self.static_token_text)
                        } else {
                            None
                        }
                    });
                    let rhs_hint = classify_rhs_hint(
                        &rhs_txt,
                        &param_names,
                        ann_txt.as_deref(),
                        ctx.interner,
                    );
                    contributions.push(UnresolvedAttrContribution {
                        attr_name: ctx.interner.intern(&attr),
                        rhs_hint,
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
        let is_python = self.scope_config.language_name == "python";
        let entry_port = graph.new_tagged_scope(ScopeTag::Function);
        let mut stub_entry_scopes = BTreeMap::new();
        let mut has_self_attr_write = false;
        let mut local_imports: Vec<RawImportSpec> = Vec::new();
        let arena = &boundary.arena;

        // 栈元素：(node_id, cur_scope, enclosing_non_class, enclosing_non_comp)
        let mut stack: Vec<(NodeId, ScopeId, ScopeId, ScopeId)> =
            vec![(boundary.node, entry_port, entry_port, entry_port)];

        while let Some((nid, cur_scope, non_class, non_comp)) = stack.pop() {
            let hdr = arena.nodes[nid.0 as usize];
            let mut node_scope = cur_scope;
            let mut next_non_class = non_class;
            let mut next_non_comp = non_comp;

            for rule in self.tables.scope_rules {
                if rule.node_kind != hdr.kind {
                    continue;
                }
                match rule.action {
                    StaticScopeAction::OpenScope { tag } => {
                        let st = parse_scope_tag(tag);
                        let inner = graph.new_tagged_scope(st);
                        if is_python && st == ScopeTag::Function {
                            // Python 类内方法 LEX 边跨越类体，直连外层非类作用域（规格 04 §2.3）
                            graph.add_edge(inner, EdgeLabel::Lex, non_class);
                            next_non_class = inner;
                            next_non_comp = inner;
                        } else if is_python && st == ScopeTag::Class {
                            graph.add_edge(inner, EdgeLabel::ClassLex, node_scope);
                        } else if is_python && st == ScopeTag::Comprehension {
                            graph.add_edge(inner, EdgeLabel::Lex, node_scope);
                            graph.add_edge(inner, EdgeLabel::TargetHost, non_comp);
                        } else {
                            graph.add_edge(inner, EdgeLabel::Lex, node_scope);
                            if st != ScopeTag::Class {
                                next_non_class = inner;
                            }
                            if st != ScopeTag::Comprehension {
                                next_non_comp = inner;
                            }
                        }
                        node_scope = inner;
                    }
                    StaticScopeAction::Declare {
                        name_slot,
                        namespace,
                        entity_kind,
                        visibility,
                    } => {
                        if let Some(name) =
                            text_at_slot(arena, nid, name_slot as usize, self.static_token_text)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            let sym = ctx.interner.intern(&name);
                            let cid = CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local);
                            let ek = parse_entity_kind(entity_kind);
                            let assoc = if ek == EntityKind::Type {
                                Some(graph.new_tagged_scope(ScopeTag::MemberScope))
                            } else {
                                None
                            };
                            graph.add_decl(
                                node_scope,
                                parse_ns(namespace),
                                sym,
                                cid,
                                DeclMeta {
                                    visibility: parse_visibility(visibility),
                                    entity_kind: ek,
                                    assoc_scope: assoc,
                                    type_term: None,
                                },
                            );
                        }
                    }
                    StaticScopeAction::Reference {
                        name_slot,
                        namespace,
                    } => {
                        if let Some(name) =
                            text_at_slot(arena, nid, name_slot as usize, self.static_token_text)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            graph.add_ref(Ref {
                                scope: node_scope,
                                namespace: parse_ns(namespace),
                                name: ctx.interner.intern(&name),
                                canonical_ast_id: CanonicalAstId::new(
                                    ctx.file_id,
                                    ctx.boundary_id,
                                    local,
                                ),
                            });
                        }
                    }
                    StaticScopeAction::Import { path_slot, is_star } => {
                        if let Some(path) =
                            text_at_slot(arena, nid, path_slot as usize, self.static_token_text)
                        {
                            let clean = strip_quotes(&path);
                            if !clean.is_empty() {
                                local_imports.push(RawImportSpec {
                                    specifier: clean.into(),
                                    relative_level: clean
                                        .bytes()
                                        .take_while(|&b| b == b'.')
                                        .count() as u8,
                                });
                                if let Some(local) = ctx.ast_ids.local_of(nid) {
                                    let imp_scope = graph.new_tagged_scope(ScopeTag::Module);
                                    graph.add_edge(
                                        node_scope,
                                        if is_star {
                                            EdgeLabel::StarImp
                                        } else {
                                            EdgeLabel::Imp
                                        },
                                        imp_scope,
                                    );
                                    let mod_name =
                                        clean.rsplit(['/', '.']).next().unwrap_or(clean);
                                    graph.add_decl(
                                        node_scope,
                                        Namespace::Value,
                                        ctx.interner.intern(mod_name),
                                        CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local),
                                        DeclMeta {
                                            visibility: Visibility::Private,
                                            entity_kind: EntityKind::Module,
                                            assoc_scope: Some(imp_scope),
                                            type_term: None,
                                        },
                                    );
                                }
                            }
                        }
                    }
                    StaticScopeAction::Export { name_slot } => {
                        if let Some(name) =
                            text_at_slot(arena, nid, name_slot as usize, self.static_token_text)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            graph.add_decl(
                                node_scope,
                                Namespace::Value,
                                ctx.interner.intern(&name),
                                CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local),
                                DeclMeta {
                                    visibility: Visibility::Public,
                                    entity_kind: EntityKind::Value,
                                    assoc_scope: None,
                                    type_term: None,
                                },
                            );
                        }
                    }
                    StaticScopeAction::MemberAccess {
                        recv_slot,
                        member_slot: _,
                    } => {
                        if let Some(recv) =
                            text_at_slot(arena, nid, recv_slot as usize, self.static_token_text)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            graph.add_ref(Ref {
                                scope: node_scope,
                                namespace: Namespace::Value,
                                name: ctx.interner.intern(&recv),
                                canonical_ast_id: CanonicalAstId::new(
                                    ctx.file_id,
                                    ctx.boundary_id,
                                    local,
                                ),
                            });
                        }
                    }
                    StaticScopeAction::NarrowingGuard { .. } => {
                        let narrowed_scope = graph.new_tagged_scope(ScopeTag::Block);
                        graph.add_edge(narrowed_scope, EdgeLabel::Lex, node_scope);
                        node_scope = narrowed_scope;
                        next_non_class = narrowed_scope;
                        next_non_comp = narrowed_scope;
                    }
                    StaticScopeAction::Raw { .. } => {}
                }
            }

            for rule in self.tables.typing_rules {
                if rule.node_kind != hdr.kind {
                    continue;
                }
                match rule.action {
                    StaticTypingAction::SelfAttrWrite { .. } => {
                        has_self_attr_write = true;
                    }
                    StaticTypingAction::Literal { .. }
                    | StaticTypingAction::Annotation { .. }
                    | StaticTypingAction::CallReturn { .. }
                    | StaticTypingAction::MemberType { .. }
                    | StaticTypingAction::AssignFlow { .. }
                    | StaticTypingAction::Raw { .. } => {}
                }
            }

            for slot in arena.node_slots(nid).iter().rev() {
                match slot.decode() {
                    DecodedSlot::LocalNode(child) => stack.push((
                        NodeId(child),
                        node_scope,
                        next_non_class,
                        next_non_comp,
                    )),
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
            local_imports: local_imports.into_boxed_slice(),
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
    fn table_driven_driver_extracts_decls_refs_local_imports_and_typed_summary() {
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
            StaticScopeRule {
                name: "local_imp",
                node_kind: 13,
                action: StaticScopeAction::Import {
                    path_slot: 0,
                    is_star: false,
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
            language_name: "python",
            trait_impls: &[],
            scope_rules: SCOPE_RULES,
            typing_rules: TYPING_RULES,
        };
        let drv = TableDrivenSemanticDriver::new(tables, ScopeLanguageConfig::python());

        let src = "xy42os";
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0);
        rt.start_node(10, false, 0);
        rt.push_token(20, 0, 1, true); // "x"
        rt.finish_node();
        rt.start_node(11, false, 0);
        rt.push_token(20, 0, 1, true); // "x"
        rt.finish_node();
        rt.start_node(12, false, 0);
        rt.push_token(20, 1, 1, true); // "y"
        rt.push_token(21, 2, 2, true); // "42"
        rt.finish_node();
        rt.start_node(13, false, 0);
        rt.push_token(20, 4, 2, true); // "os"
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
        assert_eq!(iface.imports.len(), 1);

        let mod_graph = drv.build_module_interface_graph(&ctx, &out.subtree);
        assert!(!mod_graph.graph.decls.is_empty());

        let summary = drv.extract_boundary_summary(&ctx, &out.subtree).unwrap();
        assert_eq!(summary.contributions.len(), 1);
        assert_eq!(
            summary.contributions[0].rhs_hint,
            UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Int)
        );

        let body = drv.build_body_scope_graph(&ctx, &out.subtree);
        assert!(body.has_self_attr_write);
        assert_eq!(body.local_imports.len(), 1);
        assert_eq!(&*body.local_imports[0].specifier, "os");
        assert!(body.graph.decls.len() >= 1);
        assert_eq!(body.graph.refs.len(), 1);
        let res = body.graph.resolve_ref(&body.graph.refs[0], drv.scope_config());
        assert!(matches!(res, crate::scope::Resolution::Exact(_)));
    }
}
