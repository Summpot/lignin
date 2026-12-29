//! Layer 2 semantic driver interface, read-only build context and table-driven implementation.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lignin_base::{
    BoundaryId, CanonicalAstId, ConcurrentInterner, FileId, NodeId, ScopeId, SymbolId,
};
use lignin_std::{
    OwnedScopeAction, OwnedSemFactTables, OwnedTypingAction, StaticSemFactTables,
    StaticSyntaxLanguage,
};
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
            function_owners: BTreeMap::new(),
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

/// Walks the green arena directly using semantic fact tables from a static or dynamic language
/// package. Traversal requires no FFI calls or tree copies.
pub struct TableDrivenSemanticDriver {
    pub tables: Arc<OwnedSemFactTables>,
    pub scope_config: ScopeLanguageConfig,
    pub static_token_text: fn(u16) -> Option<&'static str>,
}

impl TableDrivenSemanticDriver {
    pub fn new(tables: StaticSemFactTables, scope_config: ScopeLanguageConfig) -> Self {
        Self {
            tables: Arc::new(OwnedSemFactTables::from_static(&tables, "")),
            scope_config,
            static_token_text: |_| None,
        }
    }

    pub fn from_owned(tables: Arc<OwnedSemFactTables>, scope_config: ScopeLanguageConfig) -> Self {
        Self {
            tables,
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

/// Reads a slot's text from a static token, dynamic token or composite child such as `DottedName`
/// or `ImportSpec`.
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

fn star_import(
    arena: &GreenArena,
    node: NodeId,
    path_slot: u16,
    text: fn(u16) -> Option<&'static str>,
) -> bool {
    text_at_slot(arena, node, 0, text).as_deref() == Some("from")
        && text_at_slot(arena, node, path_slot as usize + 2, text).as_deref() == Some("*")
}

fn import_bindings(
    arena: &GreenArena,
    node: NodeId,
    index: usize,
    path: &str,
    language: &str,
    text: fn(u16) -> Option<&'static str>,
) -> Vec<(NodeId, String)> {
    let at = |node, slot| text_at_slot(arena, node, slot, text);
    if language == "python" {
        let alias = |node: NodeId| {
            let DecodedSlot::LocalNode(child) = arena.node_slots(node).get(1)?.decode() else {
                return None;
            };
            let child = NodeId(child);
            (at(child, 0).as_deref() == Some("as"))
                .then(|| at(child, 1))
                .flatten()
        };
        if at(node, 0).as_deref() == Some("from") {
            let mut names = Vec::new();
            let mut stack = vec![node];
            while let Some(current) = stack.pop() {
                let slots = arena.node_slots(current);
                if current != node
                    && slots.len() == 2
                    && matches!(slots[0].decode(), DecodedSlot::LocalToken(_))
                    && let Some(name) = alias(current).or_else(|| at(current, 0))
                    && name
                        .chars()
                        .next()
                        .is_some_and(|c| c == '_' || c.is_alphabetic())
                {
                    names.push((current, name));
                    continue;
                }
                let skip = if current == node { index + 2 } else { 0 };
                for slot in slots.iter().skip(skip).rev() {
                    if let DecodedSlot::LocalNode(child) = slot.decode() {
                        stack.push(NodeId(child));
                    }
                }
            }
            return names;
        }
        let name = alias(node).unwrap_or_else(|| path.split('.').next().unwrap_or(path).to_owned());
        return vec![(node, name)];
    }
    if language == "go"
        && index > 0
        && let Some(alias) = at(node, index - 1)
    {
        return if matches!(alias.as_str(), "_" | ".") {
            Vec::new()
        } else {
            vec![(node, alias)]
        };
    }
    vec![(node, path.rsplit('/').next().unwrap_or(path).to_owned())]
}

fn import_path(
    arena: &GreenArena,
    node: NodeId,
    index: usize,
    text: fn(u16) -> Option<&'static str>,
) -> Option<String> {
    let mut path = text_at_slot(arena, node, index, text).unwrap_or_default();
    if index > 0 && text_at_slot(arena, node, 0, text).as_deref() == Some("from") {
        let dots = (1..index)
            .filter_map(|i| text_at_slot(arena, node, i, text))
            .collect::<String>();
        path.insert_str(0, &dots);
    }
    (!path.is_empty()).then_some(path)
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

struct Assignment {
    lhs: String,
    rhs: String,
    annotation: Option<String>,
    binds: bool,
}

fn identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
        && chars.all(|c| c == '_' || c.is_alphanumeric())
}

impl Assignment {
    fn self_field(&self) -> Option<&str> {
        let (receiver, field) = self.lhs.split_once('.')?;
        (receiver.trim() == "self" && identifier(field.trim())).then_some(field.trim())
    }
}

fn assignment(
    arena: &GreenArena,
    node: NodeId,
    left: u16,
    right: u16,
    text: fn(u16) -> Option<&'static str>,
) -> Option<Assignment> {
    let slots = arena.node_slots(node);
    let tail = text_at_slot(arena, node, right as usize, text)?;
    let lhs = text_at_slot(arena, node, left as usize, text)?;
    // A context manager binds the target after its source expression.
    if right < left {
        let target = lhs.strip_prefix("as")?.trim();
        if !identifier(target) {
            return None;
        }
        return Some(Assignment {
            lhs: target.to_owned(),
            rhs: tail,
            annotation: None,
            binds: true,
        });
    }
    let mut suffix = tail;
    for i in right as usize + 1..slots.len() {
        if let Some(part) = text_at_slot(arena, node, i, text) {
            suffix.push_str(&part);
        }
    }
    let suffix = suffix.trim_end_matches(';').trim();
    let (annotation, rhs, binds) = if let Some(rhs) = suffix
        .strip_prefix(":=")
        .or_else(|| suffix.strip_prefix('='))
    {
        (None, rhs, true)
    } else if let Some(typed) = suffix.strip_prefix(':') {
        let (annotation, rhs) = typed.split_once('=').unwrap_or((typed, ""));
        (Some(annotation.trim().to_owned()), rhs, true)
    } else if let Some((_, rhs)) = suffix.split_once('=') {
        (None, rhs, false)
    } else {
        return None;
    };
    Some(Assignment {
        lhs,
        rhs: rhs.trim().to_owned(),
        annotation,
        binds,
    })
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

/// Infers an unresolved Layer 2a type hint using only the right-hand side and local parameters.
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
    // 1. Check for a function parameter.
    if let Some(pos) = param_names.iter().position(|p| p == t) {
        return UnresolvedTypeHint::ParamRef(pos as u16);
    }
    // 2. Recognize built-in literals.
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
    if !num_candidate.is_empty()
        && num_candidate
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'_')
    {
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
    // 3. Recognize constructor paths such as `Repo(...)` or `pkg.User(...)`.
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

impl TableDrivenSemanticDriver {
    fn module_values(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        arena: &GreenArena,
        node: NodeId,
    ) -> Vec<(SymbolId, CanonicalAstId)> {
        if self.scope_config.language_name != "python" {
            return Vec::new();
        }
        let kind = arena.nodes[node.0 as usize].kind;
        let mut names = Vec::new();
        for rule in self
            .tables
            .typing_rules
            .iter()
            .filter(|r| r.node_kind == kind)
        {
            let OwnedTypingAction::AssignFlow { lhs_slot, rhs_slot } = rule.action else {
                continue;
            };
            let Some(write) = assignment(arena, node, lhs_slot, rhs_slot, self.static_token_text)
            else {
                continue;
            };
            if !write.binds || !write.lhs.split(',').all(|n| identifier(n.trim())) {
                continue;
            }
            let Some(DecodedSlot::LocalNode(lhs)) = arena
                .node_slots(node)
                .get(lhs_slot as usize)
                .map(|s| s.decode())
            else {
                continue;
            };
            let mut work = vec![NodeId(lhs)];
            while let Some(n) = work.pop() {
                let k = arena.nodes[n.0 as usize].kind;
                if let Some(slot) = self.tables.scope_rules.iter().find_map(|r| match r.action {
                    OwnedScopeAction::Reference { name_slot, .. } if r.node_kind == k => {
                        Some(name_slot)
                    }
                    _ => None,
                }) && let Some(name) =
                    text_at_slot(arena, n, slot as usize, self.static_token_text)
                    && let Some(local) = ctx.ast_ids.local_of(n)
                {
                    names.push((
                        ctx.interner.intern(&name),
                        CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local),
                    ));
                } else {
                    work.extend(arena.node_slots(n).iter().rev().filter_map(
                        |s| match s.decode() {
                            DecodedSlot::LocalNode(id) => Some(NodeId(id)),
                            _ => None,
                        },
                    ));
                }
            }
        }
        names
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
        let mut stack = vec![(erased_skeleton.node, true)];
        while let Some((nid, mut is_root)) = stack.pop() {
            let hdr = &arena.nodes[nid.0 as usize];
            if is_root {
                for (symbol, site) in self.module_values(ctx, arena, nid) {
                    if !iface.exports.iter().any(|entry| entry.0 == symbol) {
                        iface
                            .exports
                            .push((symbol, Namespace::Value, EntityKind::Value, site));
                    }
                }
            }
            for slot in arena.node_slots(nid) {
                if let DecodedSlot::BoundaryStub(stub_idx) = slot.decode()
                    && let Some(stub) = arena.boundary_stubs.get(stub_idx as usize)
                {
                    iface.stub_boundaries.push(stub.boundary_id);
                }
            }
            for rule in &self.tables.scope_rules {
                if rule.node_kind != hdr.kind {
                    continue;
                }
                match &rule.action {
                    OwnedScopeAction::OpenScope { .. } => is_root = false,
                    OwnedScopeAction::Declare {
                        name_slot,
                        namespace,
                        entity_kind,
                        visibility,
                    } => {
                        if is_root
                            && let Some(name) = text_at_slot(
                                arena,
                                nid,
                                *name_slot as usize,
                                self.static_token_text,
                            )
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
                    OwnedScopeAction::Export { name_slot } => {
                        if is_root
                            && let Some(name) = text_at_slot(
                                arena,
                                nid,
                                *name_slot as usize,
                                self.static_token_text,
                            )
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            let sym = ctx.interner.intern(&name);
                            let cid = CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local);
                            iface
                                .exports
                                .push((sym, Namespace::Value, EntityKind::Value, cid));
                        }
                    }
                    OwnedScopeAction::Import { path_slot, is_star } => {
                        if let Some(path) =
                            import_path(arena, nid, *path_slot as usize, self.static_token_text)
                        {
                            let clean = strip_quotes(&path);
                            if !clean.is_empty() {
                                let sym = ctx.interner.intern(clean);
                                iface.imports.push((
                                    sym,
                                    u8::from(
                                        *is_star
                                            || star_import(
                                                arena,
                                                nid,
                                                *path_slot,
                                                self.static_token_text,
                                            ),
                                    ),
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
            for slot in arena.node_slots(nid).iter().rev() {
                if let DecodedSlot::LocalNode(child) = slot.decode() {
                    stack.push((NodeId(child), is_root));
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
        let mut class_owners = BTreeMap::new();
        let mut function_owners = BTreeMap::new();
        let arena = &erased_skeleton.arena;
        let mut stack = vec![(erased_skeleton.node, root_scope, root_scope)];
        while let Some((nid, cur_scope, mut non_class)) = stack.pop() {
            let hdr = arena.nodes[nid.0 as usize];
            let mut node_scope = cur_scope;
            let mut declaration = None;
            if node_scope == root_scope {
                for (symbol, site) in self.module_values(ctx, arena, nid) {
                    if graph
                        .lookup_local(node_scope, Namespace::Value, symbol)
                        .is_empty()
                    {
                        let meta = DeclMeta {
                            visibility: Visibility::Public,
                            entity_kind: EntityKind::Value,
                            assoc_scope: None,
                            type_term: None,
                        };
                        graph.add_decl(node_scope, Namespace::Value, symbol, site, meta.clone());
                        graph.add_decl(export_scope, Namespace::Value, symbol, site, meta);
                    }
                }
            }

            for rule in &self.tables.scope_rules {
                if rule.node_kind != hdr.kind {
                    continue;
                }
                match &rule.action {
                    OwnedScopeAction::OpenScope { tag } => {
                        let st = parse_scope_tag(tag);
                        let inner = graph.new_tagged_scope(st);
                        if is_python && st == ScopeTag::Class {
                            graph.add_edge(inner, EdgeLabel::ClassLex, node_scope);
                            if let Some(owner) = declaration {
                                class_owners.insert(inner, owner);
                            }
                        } else {
                            if st == ScopeTag::Function
                                && let Some(&owner) = class_owners.get(&node_scope)
                            {
                                function_owners.insert(inner, owner);
                            }
                            let parent = if is_python && st == ScopeTag::Function {
                                non_class
                            } else {
                                node_scope
                            };
                            graph.add_edge(inner, EdgeLabel::Lex, parent);
                            non_class = inner;
                        }
                        node_scope = inner;
                    }
                    OwnedScopeAction::Declare {
                        name_slot,
                        namespace,
                        entity_kind,
                        visibility,
                    } => {
                        if let Some(name) =
                            text_at_slot(arena, nid, *name_slot as usize, self.static_token_text)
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
                            declaration =
                                Some(graph.add_decl(node_scope, ns, sym, cid, meta.clone()));
                            if let Some(&owner) = class_owners.get(&node_scope) {
                                graph.inject_open_member_decl(
                                    owner,
                                    EdgeLabel::Method,
                                    sym,
                                    cid,
                                    meta.clone(),
                                );
                            }
                            if vis == Visibility::Public && node_scope == root_scope {
                                graph.add_decl(export_scope, ns, sym, cid, meta);
                            }
                        }
                    }
                    OwnedScopeAction::Export { name_slot } => {
                        if let Some(name) =
                            text_at_slot(arena, nid, *name_slot as usize, self.static_token_text)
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
                    OwnedScopeAction::Import { path_slot, is_star } => {
                        if let Some(path) =
                            import_path(arena, nid, *path_slot as usize, self.static_token_text)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            let clean = strip_quotes(&path);
                            if !clean.is_empty() {
                                let imp_scope = graph.new_tagged_scope(ScopeTag::Module);
                                let edge = if *is_star
                                    || (node_scope == root_scope
                                        && star_import(
                                            arena,
                                            nid,
                                            *path_slot,
                                            self.static_token_text,
                                        )) {
                                    EdgeLabel::StarImp
                                } else {
                                    EdgeLabel::Imp
                                };
                                graph.add_edge(node_scope, edge, imp_scope);
                                for (declaration, name) in import_bindings(
                                    arena,
                                    nid,
                                    *path_slot as usize,
                                    clean,
                                    &self.tables.language_name,
                                    self.static_token_text,
                                ) {
                                    let local = ctx.ast_ids.local_of(declaration).unwrap_or(local);
                                    graph.add_decl(
                                        node_scope,
                                        Namespace::Value,
                                        ctx.interner.intern(&name),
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
                    _ => {}
                }
            }

            for slot in arena.node_slots(nid).iter().rev() {
                match slot.decode() {
                    DecodedSlot::LocalNode(child) => {
                        stack.push((NodeId(child), node_scope, non_class))
                    }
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
            function_owners,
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
        // Collect parameter names in this boundary to recognize `ParamRef(i)`.
        let mut param_names: Vec<String> = Vec::new();
        for ti in &self.tables.trait_impls {
            if ti.trait_name == "ParamDecl" {
                for (i, hdr) in arena.nodes.iter().enumerate() {
                    if hdr.kind == ti.node_kind {
                        let slot = ti
                            .methods
                            .iter()
                            .find(|m| m.name == "name")
                            .and_then(|m| m.slot_index)
                            .unwrap_or(0);
                        if let Some(pn) = text_at_slot(
                            arena,
                            NodeId(i as u32),
                            slot as usize,
                            self.static_token_text,
                        ) {
                            param_names.push(pn);
                        }
                    }
                }
            }
        }

        let mut contributions = Vec::new();
        for (i, hdr) in arena.nodes.iter().enumerate() {
            let nid = NodeId(i as u32);
            for rule in &self.tables.typing_rules {
                if rule.node_kind != hdr.kind {
                    continue;
                }
                if let OwnedTypingAction::AssignFlow { lhs_slot, rhs_slot } = &rule.action
                    && self.tables.language_name == "python"
                    && let Some(write) =
                        assignment(arena, nid, *lhs_slot, *rhs_slot, self.static_token_text)
                    && let Some(field) = write.self_field()
                    && let Some(local) = ctx.ast_ids.local_of(nid)
                {
                    contributions.push(UnresolvedAttrContribution {
                        attr_name: ctx.interner.intern(field),
                        rhs_hint: classify_rhs_hint(
                            &write.rhs,
                            &param_names,
                            write.annotation.as_deref(),
                            ctx.interner,
                        ),
                        site: CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local),
                    });
                }
                if let OwnedTypingAction::SelfAttrWrite {
                    attr_slot,
                    rhs_slot,
                } = &rule.action
                    && let Some(attr) =
                        text_at_slot(arena, nid, *attr_slot as usize, self.static_token_text)
                    && let Some(local) = ctx.ast_ids.local_of(nid)
                {
                    let rhs_txt =
                        text_at_slot(arena, nid, *rhs_slot as usize, self.static_token_text)
                            .unwrap_or_default();
                    let ann_txt = self.tables.typing_rules.iter().find_map(|tr| {
                        if tr.node_kind == hdr.kind
                            && let OwnedTypingAction::Annotation { type_slot } = &tr.action
                        {
                            text_at_slot(arena, nid, *type_slot as usize, self.static_token_text)
                        } else {
                            None
                        }
                    });
                    let rhs_hint =
                        classify_rhs_hint(&rhs_txt, &param_names, ann_txt.as_deref(), ctx.interner);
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
        let mut members = BTreeMap::new();
        let mut literal_types = BTreeMap::new();
        let mut narrowings = BTreeMap::new();
        let mut switches = BTreeMap::new();
        let mut writes = BTreeMap::new();
        let mut name_jumps = BTreeMap::new();
        let mut external_scopes = BTreeMap::new();
        let mut star_imports = Vec::new();
        let mut calls = BTreeMap::new();
        let mut annotations = BTreeMap::new();
        let mut binding_sites = BTreeSet::new();
        let mut has_self_attr_write = false;
        let mut imported_names = BTreeMap::new();
        let mut local_imports: Vec<RawImportSpec> = Vec::new();
        let arena = &boundary.arena;
        let semantic_child = |n: NodeId, index: usize| {
            let DecodedSlot::LocalNode(raw) = arena.node_slots(n).get(index)?.decode() else {
                return None;
            };
            let mut child = NodeId(raw);
            // Pratt atoms can be wrapped by a single expression node.
            while let [slot] = arena.node_slots(child) {
                if let DecodedSlot::LocalNode(raw) = slot.decode() {
                    child = NodeId(raw);
                } else {
                    break;
                }
            }
            ctx.ast_ids
                .local_of(child)
                .map(|local| CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local))
        };

        // Both member-access and member-type identify the receiver and name.
        // A grammar may specify either or both for a given access site.
        let mut record_member = |nid: NodeId, recv_slot: u16, member_slot: u16| {
            let Some(local) = ctx.ast_ids.local_of(nid) else {
                return;
            };
            let site = CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local);
            if let std::collections::btree_map::Entry::Vacant(entry) = members.entry(site)
                && let Some(recv) = semantic_child(nid, recv_slot as usize)
                && let Some(name) =
                    text_at_slot(arena, nid, member_slot as usize, self.static_token_text)
            {
                let name = name.trim_start_matches('.').trim();
                if !name.is_empty() && name.chars().all(|c| c == '_' || c.is_alphanumeric()) {
                    entry.insert((recv, ctx.interner.intern(name)));
                }
            }
        };

        // Track each node's scope and its nearest non-class and non-comprehension scopes.
        let mut stack: Vec<(NodeId, ScopeId, ScopeId, ScopeId)> =
            vec![(boundary.node, entry_port, entry_port, entry_port)];

        while let Some((nid, cur_scope, non_class, non_comp)) = stack.pop() {
            let hdr = arena.nodes[nid.0 as usize];
            let mut node_scope = cur_scope;
            let mut next_non_class = non_class;
            let mut next_non_comp = non_comp;
            let mut guarded_body = None;

            for rule in &self.tables.scope_rules {
                if rule.node_kind != hdr.kind {
                    continue;
                }
                match &rule.action {
                    OwnedScopeAction::OpenScope { tag } => {
                        let st = parse_scope_tag(tag);
                        let inner = graph.new_tagged_scope(st);
                        if is_python && st == ScopeTag::Function {
                            // A Python method's lexical parent skips the class body.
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
                    OwnedScopeAction::Declare {
                        name_slot,
                        namespace,
                        entity_kind,
                        visibility,
                    } => {
                        if let Some(name) =
                            text_at_slot(arena, nid, *name_slot as usize, self.static_token_text)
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
                    OwnedScopeAction::Reference {
                        name_slot,
                        namespace,
                    } => {
                        if binding_sites.contains(&nid) {
                            continue;
                        }
                        if let Some(name) =
                            text_at_slot(arena, nid, *name_slot as usize, self.static_token_text)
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
                    OwnedScopeAction::Import { path_slot, is_star } => {
                        if let Some(path) =
                            import_path(arena, nid, *path_slot as usize, self.static_token_text)
                        {
                            let clean = strip_quotes(&path);
                            if !clean.is_empty() {
                                let import = RawImportSpec {
                                    specifier: clean.trim_start_matches('.').into(),
                                    relative_level: clean.bytes().take_while(|&b| b == b'.').count()
                                        as u8,
                                };
                                let star = (*is_star
                                    || star_import(arena, nid, *path_slot, self.static_token_text))
                                    && ctx.boundary_id == BoundaryId::ROOT
                                    && node_scope == entry_port;
                                if star {
                                    star_imports.push(import.clone());
                                }
                                local_imports.push(import.clone());
                                if let Some(local) = ctx.ast_ids.local_of(nid) {
                                    let imp_scope = graph.new_tagged_scope(ScopeTag::Module);
                                    graph.add_edge(
                                        node_scope,
                                        if star {
                                            EdgeLabel::StarImp
                                        } else {
                                            EdgeLabel::Imp
                                        },
                                        imp_scope,
                                    );
                                    for (declaration, name) in import_bindings(
                                        arena,
                                        nid,
                                        *path_slot as usize,
                                        clean,
                                        &self.tables.language_name,
                                        self.static_token_text,
                                    ) {
                                        let local =
                                            ctx.ast_ids.local_of(declaration).unwrap_or(local);
                                        let original = if declaration != nid {
                                            text_at_slot(
                                                arena,
                                                declaration,
                                                0,
                                                self.static_token_text,
                                            )
                                            .map(|name| ctx.interner.intern(&name))
                                        } else {
                                            None
                                        };
                                        imported_names.insert(
                                            CanonicalAstId::new(
                                                ctx.file_id,
                                                ctx.boundary_id,
                                                local,
                                            ),
                                            (import.clone(), original),
                                        );

                                        graph.add_decl(
                                            node_scope,
                                            Namespace::Value,
                                            ctx.interner.intern(&name),
                                            CanonicalAstId::new(
                                                ctx.file_id,
                                                ctx.boundary_id,
                                                local,
                                            ),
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
                    }
                    OwnedScopeAction::Export { name_slot } => {
                        if let Some(name) =
                            text_at_slot(arena, nid, *name_slot as usize, self.static_token_text)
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
                    OwnedScopeAction::MemberAccess {
                        recv_slot,
                        member_slot,
                    } => record_member(nid, *recv_slot, *member_slot),
                    OwnedScopeAction::NarrowingGuard {
                        cond_slot,
                        body_slot,
                    } => {
                        let Some(expr) =
                            text_at_slot(arena, nid, *cond_slot as usize, self.static_token_text)
                        else {
                            continue;
                        };
                        if self.scope_config.language_name == "go" {
                            let subject = expr.rsplit(';').next().unwrap_or("").trim();
                            if let Some((binding, value)) = subject.split_once(":=")
                                && identifier(binding.trim())
                                && value
                                    .split_whitespace()
                                    .collect::<String>()
                                    .ends_with(".(type)")
                            {
                                let switch = graph.new_tagged_scope(ScopeTag::Block);
                                graph.add_edge(switch, EdgeLabel::Lex, node_scope);
                                let name = ctx.interner.intern(binding.trim());
                                switches.insert(switch, name);
                                if let Some(site) = semantic_child(nid, *cond_slot as usize) {
                                    graph.add_decl(
                                        switch,
                                        Namespace::Value,
                                        name,
                                        site,
                                        DeclMeta {
                                            visibility: Visibility::Private,
                                            entity_kind: EntityKind::Value,
                                            assoc_scope: None,
                                            type_term: None,
                                        },
                                    );
                                }
                                guarded_body = Some((*body_slot as usize, switch));
                            } else if let Some(&name) = switches.get(&node_scope)
                                && let Some(ty) = expr.strip_prefix("case")
                                && !ty.contains(',')
                            {
                                let case = graph.new_tagged_scope(ScopeTag::Block);
                                graph.add_edge(case, EdgeLabel::Lex, node_scope);
                                narrowings.insert(case, (name, ty.trim().to_owned()));
                                guarded_body = Some((*body_slot as usize, case));
                            }
                            continue;
                        }
                        let Some(args) = expr
                            .strip_prefix("isinstance")
                            .map(str::trim)
                            .and_then(|s| s.strip_prefix('('))
                            .and_then(|s| s.strip_suffix(')'))
                        else {
                            continue;
                        };
                        let Some((binding, ty)) = args.split_once(',') else {
                            continue;
                        };
                        if !identifier(binding.trim()) || ty.contains(')') {
                            continue;
                        }
                        let narrowed = graph.new_tagged_scope(ScopeTag::Block);
                        graph.add_edge(narrowed, EdgeLabel::Lex, node_scope);
                        narrowings.insert(
                            narrowed,
                            (ctx.interner.intern(binding.trim()), ty.trim().to_owned()),
                        );
                        guarded_body = Some((*body_slot as usize, narrowed));
                    }
                    OwnedScopeAction::NameJump { global } => {
                        let edge = if *global {
                            EdgeLabel::GlobalJmp
                        } else {
                            EdgeLabel::NonlocalJmp
                        };
                        let mut pending = arena
                            .node_slots(nid)
                            .iter()
                            .skip(1)
                            .copied()
                            .collect::<Vec<_>>();
                        while let Some(slot) = pending.pop() {
                            match slot.decode() {
                                DecodedSlot::LocalToken(t) => {
                                    let name = arena.token_str(t, self.static_token_text);
                                    if identifier(name) {
                                        name_jumps.insert(ctx.interner.intern(name), edge);
                                    }
                                }
                                DecodedSlot::LocalNode(child) => {
                                    pending.extend_from_slice(arena.node_slots(NodeId(child)))
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }

            for rule in &self.tables.typing_rules {
                if rule.node_kind != hdr.kind {
                    continue;
                }
                match &rule.action {
                    OwnedTypingAction::SelfAttrWrite { .. } => {
                        has_self_attr_write = true;
                    }
                    OwnedTypingAction::CallReturn { callee_slot } => {
                        if let Some(target) = semantic_child(nid, *callee_slot as usize)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            calls.insert(
                                CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local),
                                target,
                            );
                        }
                    }
                    OwnedTypingAction::Annotation { type_slot } => {
                        if let Some(name) =
                            text_at_slot(arena, nid, *type_slot as usize, self.static_token_text)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            annotations.insert(
                                CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local),
                                ctx.interner.intern(&name),
                            );
                        }
                    }
                    OwnedTypingAction::AssignFlow { lhs_slot, rhs_slot } => {
                        let Some(write) =
                            assignment(arena, nid, *lhs_slot, *rhs_slot, self.static_token_text)
                        else {
                            continue;
                        };
                        let named = is_python
                            && text_at_slot(arena, nid, *rhs_slot as usize, self.static_token_text)
                                .as_deref()
                                == Some(":=");
                        let bind_scope = if named {
                            graph.resolve_walrus_host(non_comp)
                        } else {
                            node_scope
                        };
                        has_self_attr_write |= is_python && write.self_field().is_some();
                        if identifier(write.lhs.trim())
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            writes.insert(
                                local,
                                crate::scope::LocalWrite {
                                    scope: bind_scope,
                                    name: ctx.interner.intern(write.lhs.trim()),
                                    annotation: write.annotation.clone(),
                                    rhs: write.rhs.clone(),
                                    context_manager: rhs_slot < lhs_slot,
                                },
                            );
                        }
                        let is_short = || {
                            text_at_slot(arena, nid, *rhs_slot as usize, self.static_token_text)
                                .is_some_and(|t| t.starts_with(":="))
                        };
                        if !write.binds
                            || (!is_python && !is_short())
                            || !write.lhs.split(',').all(|name| identifier(name.trim()))
                        {
                            continue;
                        }
                        let Some(DecodedSlot::LocalNode(lhs)) = arena
                            .node_slots(nid)
                            .get(*lhs_slot as usize)
                            .map(|s| s.decode())
                        else {
                            continue;
                        };
                        let mut names = vec![NodeId(lhs)];
                        while let Some(node) = names.pop() {
                            let kind = arena.nodes[node.0 as usize].kind;
                            if let Some(slot) =
                                self.tables.scope_rules.iter().find_map(|r| match r.action {
                                    OwnedScopeAction::Reference { name_slot, .. }
                                        if r.node_kind == kind =>
                                    {
                                        Some(name_slot)
                                    }
                                    _ => None,
                                })
                                && let Some(name) =
                                    text_at_slot(arena, node, slot as usize, self.static_token_text)
                                && let Some(local) = ctx.ast_ids.local_of(node)
                            {
                                let symbol = ctx.interner.intern(&name);
                                if (name != "_" || is_python)
                                    && !name_jumps.contains_key(&symbol)
                                    && graph
                                        .lookup_local(bind_scope, Namespace::Value, symbol)
                                        .is_empty()
                                {
                                    binding_sites.insert(node);
                                    graph.add_decl(
                                        bind_scope,
                                        Namespace::Value,
                                        symbol,
                                        CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local),
                                        DeclMeta {
                                            visibility: Visibility::Private,
                                            entity_kind: EntityKind::Value,
                                            assoc_scope: None,
                                            type_term: None,
                                        },
                                    );
                                }
                            } else {
                                names.extend(arena.node_slots(node).iter().rev().filter_map(|s| {
                                    match s.decode() {
                                        DecodedSlot::LocalNode(child) => Some(NodeId(child)),
                                        _ => None,
                                    }
                                }));
                            }
                        }
                    }
                    OwnedTypingAction::Literal { builtin } => {
                        if let Some(local) = ctx.ast_ids.local_of(nid) {
                            literal_types.insert(local, ctx.interner.intern(builtin));
                        }
                    }
                    OwnedTypingAction::MemberType {
                        recv_slot,
                        member_slot,
                    } => {
                        record_member(nid, *recv_slot, *member_slot);
                    }
                }
            }

            for (slot_no, slot) in arena.node_slots(nid).iter().enumerate().rev() {
                match slot.decode() {
                    DecodedSlot::LocalNode(child) => {
                        let scope = guarded_body
                            .filter(|(idx, _)| *idx == slot_no)
                            .map_or(node_scope, |(_, s)| s);
                        stack.push((NodeId(child), scope, next_non_class, next_non_comp))
                    }
                    DecodedSlot::External(index) => {
                        external_scopes.insert(index, node_scope);
                    }
                    DecodedSlot::BoundaryStub(stub_idx) => {
                        if let Some(stub) = arena.boundary_stubs.get(stub_idx as usize) {
                            stub_entry_scopes.insert(stub.boundary_id, node_scope);
                        }
                    }
                    _ => {}
                }
            }
        }

        let mut types = BTreeMap::new();
        for d in graph.decls.values() {
            if d.meta.entity_kind == EntityKind::Type {
                types.insert(d.name, d.id);
            }
        }
        for d in graph.decls.values_mut() {
            if let Some(name) = annotations.get(&d.canonical_ast_id) {
                let ty = types
                    .get(name)
                    .map_or(crate::TypeTerm::Dynamic, |&type_decl| {
                        crate::TypeTerm::Nominal {
                            type_decl,
                            args: Box::new([]),
                        }
                    });
                d.meta.type_term = Some(crate::TypeTerm::Callable {
                    params: Box::new([]),
                    ret: Box::new(ty),
                });
            }
        }
        BodyScopeGraph {
            members,
            literal_types,
            narrowings,
            writes,
            name_jumps,
            external_scopes,
            star_imports,
            calls,
            imported_names,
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
    use lignin_std::{StaticScopeAction, StaticTypingAction};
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
        let res = body
            .graph
            .resolve_ref(&body.graph.refs[0], drv.scope_config());
        assert!(matches!(res, crate::scope::Resolution::Exact(_)));
    }
}
