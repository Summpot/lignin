//! Layer 2 semantic driver interface, read-only build context and table-driven implementation.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lignin_base::{
    BoundaryId, CanonicalAstId, ConcurrentInterner, FileId, NodeId, ScopeId, SymbolId,
};
use lignin_std::{
    OwnedScopeAction, OwnedSemFactTables, OwnedTypingAction, StaticSemFactTables,
    StaticSyntaxLanguage, TokenText,
};
use lignin_syntax::{DecodedSlot, GreenArena, GreenSubtree, LocalAstIdMap, RawImportSpec};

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
    const SEM_TABLES: &'static StaticSemFactTables;
    const SCOPE: ScopeLanguageConfig;
    fn cfg_kinds() -> crate::CfgSyntaxKinds {
        crate::CfgSyntaxKinds::from_sem_tables(Self::SEM_TABLES)
    }
}

pub trait SemanticDriver: Send + Sync + 'static {
    fn extract_module_interface(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        erased_skeleton: &GreenSubtree,
    ) -> RawModuleInterface;

    fn build_module_interface_graph(
        &self,
        _language: lignin_base::LanguageId,
        ctx: &SemanticBuildCtx<'_>,
        erased_skeleton: &GreenSubtree,
    ) -> ModuleInterfaceGraph {
        let raw = self.extract_module_interface(ctx, erased_skeleton);
        let mut g = ScopeGraph::new();
        let root_scope = g.new_tagged_scope(self.scope_config().root_tag);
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
    tokens: TokenText,
}

impl TableDrivenSemanticDriver {
    pub fn new(
        tables: Arc<OwnedSemFactTables>,
        scope_config: ScopeLanguageConfig,
        tokens: TokenText,
    ) -> Self {
        Self {
            tables,
            scope_config,
            tokens,
        }
    }
}

/// Reads a slot's text from a static token, dynamic token or composite child such as `DottedName`
/// or `ImportSpec`.
fn text_at_slot(
    arena: &GreenArena,
    node: NodeId,
    slot_idx: usize,
    tokens: &TokenText,
) -> Option<String> {
    let static_text = |kind| tokens.get(kind);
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

/// A grammar-selected import node with access to its resolved path slot.
#[derive(Clone, Copy)]
pub struct ImportSite<'a> {
    pub arena: &'a GreenArena,
    pub node: NodeId,
    pub path_slot: usize,
    tokens: &'a TokenText,
}

impl ImportSite<'_> {
    pub fn text(&self, node: NodeId, slot: usize) -> Option<String> {
        text_at_slot(self.arena, node, slot, self.tokens)
    }

    pub fn path_import(&self) -> Option<ParsedImport> {
        let raw = self.text(self.node, self.path_slot)?;
        let path = strip_quotes(&raw);
        if path.is_empty() {
            return None;
        }
        let name = path.rsplit('/').next()?;
        Some(ParsedImport {
            path: path.into(),
            relative_level: 0,
            star: false,
            bindings: vec![(self.node, name.into())],
        })
    }
}

pub struct ParsedImport {
    pub path: String,
    pub relative_level: u8,
    pub star: bool,
    pub bindings: Vec<(NodeId, String)>,
}

impl ParsedImport {
    fn specifier(&self) -> RawImportSpec {
        RawImportSpec {
            specifier: self.path.as_str().into(),
            relative_level: self.relative_level,
        }
    }
}

/// Bind a type-switch subject, narrow its case, or narrow a named value directly.
pub enum NarrowingGuard<'a> {
    Subject(&'a str),
    Case(&'a str),
    Binding { name: &'a str, ty: &'a str },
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

/// Text selected by an assign-flow rule. The source can precede its target.
pub struct AssignmentSite {
    pub lhs: String,
    pub rhs: String,
    pub source_first: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum AssignmentBinding {
    #[default]
    Existing,
    Local,
    TargetHost,
}

#[derive(Default)]
pub struct Assignment {
    pub lhs: String,
    pub rhs: String,
    pub annotation: Option<String>,
    pub binding: AssignmentBinding,
    pub context_manager: bool,
}

/// Default for languages with alphabetic names, digits and underscores.
pub fn identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
        && chars.all(|c| c == '_' || c.is_alphanumeric())
}

impl Assignment {
    fn member_field(
        &self,
        driver: &TableDrivenSemanticDriver,
        kind: u16,
        slot: u16,
    ) -> Option<&str> {
        driver.tables.boundary_rules.iter().find_map(|rule| {
            let lignin_base::BoundaryRule::MemberWrite {
                kind: owner,
                slot: lhs,
                receiver,
                separator,
            } = rule
            else {
                return None;
            };
            if (*owner, *lhs) != (kind, slot) {
                return None;
            }
            let (target, field) = self.lhs.split_once(*separator)?;
            (target.trim() == receiver && (driver.scope_config.is_identifier)(field.trim()))
                .then_some(field.trim())
        })
    }
}

impl TableDrivenSemanticDriver {
    fn assignment(
        &self,
        arena: &GreenArena,
        node: NodeId,
        left: u16,
        right: u16,
    ) -> Option<Assignment> {
        let lhs = text_at_slot(arena, node, left as usize, &self.tokens)?;
        let mut rhs = text_at_slot(arena, node, right as usize, &self.tokens)?;
        let source_first = right < left;
        if !source_first {
            for i in right as usize + 1..arena.node_slots(node).len() {
                if let Some(part) = text_at_slot(arena, node, i, &self.tokens) {
                    rhs.push_str(&part);
                }
            }
        }
        (self.scope_config.parse_assignment)(AssignmentSite {
            lhs,
            rhs,
            source_first,
        })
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

/// Infers an unresolved Layer 2a type hint using only the right-hand side and local parameters.
fn classify_rhs_hint(
    rhs_text: &str,
    param_names: &[String],
    annotation_text: Option<&str>,
    hint: fn(&str) -> UnresolvedTypeHint,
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
    hint(t)
}

/// Classify common decimal literals. Other spellings are interpreted by language policies.
pub fn numeric_hint(t: &str) -> UnresolvedTypeHint {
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
    UnresolvedTypeHint::Dynamic
}

impl TableDrivenSemanticDriver {
    fn parse_import(&self, arena: &GreenArena, node: NodeId, slot: u16) -> Option<ParsedImport> {
        (self.scope_config.parse_import)(ImportSite {
            arena,
            node,
            path_slot: slot as usize,
            tokens: &self.tokens,
        })
    }

    /// Match the normalized target against whole grammar-selected references in
    /// source order. Reject the entire list if a member, index or other expression
    /// leaves unmatched text, so its receiver cannot become a declaration.
    fn assignment_targets(
        &self,
        arena: &GreenArena,
        node: NodeId,
        lhs_slot: u16,
        write: &Assignment,
    ) -> Option<Vec<(NodeId, String)>> {
        if write.binding == AssignmentBinding::Existing {
            return None;
        }
        let DecodedSlot::LocalNode(lhs) = arena.node_slots(node).get(lhs_slot as usize)?.decode()
        else {
            return None;
        };
        let mut rest = write.lhs.trim();
        let mut targets = Vec::new();
        let mut work = vec![NodeId(lhs)];
        while let Some(n) = work.pop() {
            let kind = arena.nodes[n.0 as usize].kind;
            let slot = self.tables.scope_rules.iter().find_map(|r| match r.action {
                OwnedScopeAction::Reference { name_slot, .. } if r.node_kind == kind => {
                    Some(name_slot)
                }
                _ => None,
            });
            if let Some(slot) = slot {
                let name = text_at_slot(arena, n, slot as usize, &self.tokens)?;
                if !(self.scope_config.is_identifier)(&name) {
                    return None;
                }
                if !targets.is_empty() {
                    rest = rest
                        .strip_prefix(self.scope_config.binding_separator?)?
                        .trim_start();
                }
                rest = rest.strip_prefix(&name)?.trim_start();
                targets.push((n, name));
            } else {
                work.extend(
                    arena
                        .node_slots(n)
                        .iter()
                        .rev()
                        .filter_map(|s| match s.decode() {
                            DecodedSlot::LocalNode(child) => Some(NodeId(child)),
                            _ => None,
                        }),
                );
            }
        }
        rest.is_empty().then_some(targets)
    }

    fn module_values(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        arena: &GreenArena,
        node: NodeId,
    ) -> Vec<(SymbolId, CanonicalAstId)> {
        if !self.scope_config.module_assignments {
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
            let Some(write) = self.assignment(arena, node, lhs_slot, rhs_slot) else {
                continue;
            };
            let Some(targets) = self.assignment_targets(arena, node, lhs_slot, &write) else {
                continue;
            };
            for (n, name) in targets {
                if let Some(local) = ctx.ast_ids.local_of(n) {
                    names.push((
                        ctx.interner.intern(&name),
                        CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local),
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
                            && let Some(name) =
                                text_at_slot(arena, nid, *name_slot as usize, &self.tokens)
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
                            && let Some(name) =
                                text_at_slot(arena, nid, *name_slot as usize, &self.tokens)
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
                        if let Some(import) = self.parse_import(arena, nid, *path_slot) {
                            iface
                                .imports
                                .push((import.specifier(), *is_star || import.star));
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
        language: lignin_base::LanguageId,
        ctx: &SemanticBuildCtx<'_>,
        erased_skeleton: &GreenSubtree,
    ) -> ModuleInterfaceGraph {
        let mut graph = ScopeGraph::new();
        let skip_class = self.scope_config.skip_class_lex_for_nested_fn;
        let root_scope = graph.new_tagged_scope(self.scope_config.root_tag);
        let export_scope = graph.new_tagged_scope(ScopeTag::Module);
        graph.add_edge(root_scope, EdgeLabel::Exp, export_scope);
        if let Some((edge, scope)) =
            graph.populate_builtins(language, ctx.interner, &self.scope_config)
        {
            graph.add_edge(root_scope, edge, scope);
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
                        if skip_class && st == ScopeTag::Class {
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
                            let parent = if skip_class && st == ScopeTag::Function {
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
                            text_at_slot(arena, nid, *name_slot as usize, &self.tokens)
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
                            text_at_slot(arena, nid, *name_slot as usize, &self.tokens)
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
                        if let Some(import) = self.parse_import(arena, nid, *path_slot)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            let imp_scope = graph.new_tagged_scope(ScopeTag::Module);
                            let edge = if *is_star || (node_scope == root_scope && import.star) {
                                EdgeLabel::StarImp
                            } else {
                                EdgeLabel::Imp
                            };
                            graph.add_edge(node_scope, edge, imp_scope);
                            for (declaration, name) in import.bindings {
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
                        if let Some(pn) =
                            text_at_slot(arena, NodeId(i as u32), slot as usize, &self.tokens)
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
            for rule in &self.tables.typing_rules {
                if rule.node_kind != hdr.kind {
                    continue;
                }
                if let OwnedTypingAction::AssignFlow { lhs_slot, rhs_slot } = &rule.action
                    && let Some(write) = self.assignment(arena, nid, *lhs_slot, *rhs_slot)
                    && let Some(field) = write.member_field(self, hdr.kind, *lhs_slot)
                    && let Some(local) = ctx.ast_ids.local_of(nid)
                {
                    contributions.push(UnresolvedAttrContribution {
                        attr_name: ctx.interner.intern(field),
                        rhs_hint: classify_rhs_hint(
                            &write.rhs,
                            &param_names,
                            write.annotation.as_deref(),
                            self.scope_config.rhs_hint,
                        ),
                        site: CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local),
                    });
                }
                if let OwnedTypingAction::SelfAttrWrite {
                    attr_slot,
                    rhs_slot,
                } = &rule.action
                    && let Some(attr) = text_at_slot(arena, nid, *attr_slot as usize, &self.tokens)
                    && let Some(local) = ctx.ast_ids.local_of(nid)
                {
                    let rhs_txt = text_at_slot(arena, nid, *rhs_slot as usize, &self.tokens)
                        .unwrap_or_default();
                    let ann_txt = self.tables.typing_rules.iter().find_map(|tr| {
                        if tr.node_kind == hdr.kind
                            && let OwnedTypingAction::Annotation { type_slot } = &tr.action
                        {
                            text_at_slot(arena, nid, *type_slot as usize, &self.tokens)
                        } else {
                            None
                        }
                    });
                    let rhs_hint = classify_rhs_hint(
                        &rhs_txt,
                        &param_names,
                        ann_txt.as_deref(),
                        self.scope_config.rhs_hint,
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
        let identifier = self.scope_config.is_identifier;
        let skip_class = self.scope_config.skip_class_lex_for_nested_fn;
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
        let mut has_member_write = false;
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
                && let Some(name) = text_at_slot(arena, nid, member_slot as usize, &self.tokens)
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
                        if skip_class && st == ScopeTag::Function {
                            // A Python method's lexical parent skips the class body.
                            graph.add_edge(inner, EdgeLabel::Lex, non_class);
                            next_non_class = inner;
                            next_non_comp = inner;
                        } else if skip_class && st == ScopeTag::Class {
                            graph.add_edge(inner, EdgeLabel::ClassLex, node_scope);
                        } else if st == ScopeTag::Comprehension {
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
                            text_at_slot(arena, nid, *name_slot as usize, &self.tokens)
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
                            text_at_slot(arena, nid, *name_slot as usize, &self.tokens)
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
                        if let Some(parsed) = self.parse_import(arena, nid, *path_slot) {
                            let import = parsed.specifier();
                            let star = (*is_star || parsed.star)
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
                                for (declaration, name) in parsed.bindings {
                                    let local = ctx.ast_ids.local_of(declaration).unwrap_or(local);
                                    let original = if declaration != nid {
                                        text_at_slot(arena, declaration, 0, &self.tokens)
                                            .map(|name| ctx.interner.intern(&name))
                                    } else {
                                        None
                                    };
                                    imported_names.insert(
                                        CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local),
                                        (import.clone(), original),
                                    );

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
                    OwnedScopeAction::Export { name_slot } => {
                        if let Some(name) =
                            text_at_slot(arena, nid, *name_slot as usize, &self.tokens)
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
                            text_at_slot(arena, nid, *cond_slot as usize, &self.tokens)
                        else {
                            continue;
                        };
                        let Some(guard) = (self.scope_config.parse_guard)(&expr) else {
                            continue;
                        };
                        let (name, ty) = match guard {
                            NarrowingGuard::Subject(binding) if identifier(binding) => {
                                let switch = graph.new_tagged_scope(ScopeTag::Block);
                                graph.add_edge(switch, EdgeLabel::Lex, node_scope);
                                let name = ctx.interner.intern(binding);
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
                                continue;
                            }
                            NarrowingGuard::Case(ty) => {
                                let Some(&name) = switches.get(&node_scope) else {
                                    continue;
                                };
                                (name, ty)
                            }
                            NarrowingGuard::Binding { name, ty } if identifier(name) => {
                                (ctx.interner.intern(name), ty)
                            }
                            _ => continue,
                        };
                        let narrowed = graph.new_tagged_scope(ScopeTag::Block);
                        graph.add_edge(narrowed, EdgeLabel::Lex, node_scope);
                        narrowings.insert(narrowed, (name, ty.to_owned()));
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
                                    let name = arena.token_str(t, |k| self.tokens.get(k));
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
                        has_member_write = true;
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
                            text_at_slot(arena, nid, *type_slot as usize, &self.tokens)
                            && let Some(local) = ctx.ast_ids.local_of(nid)
                        {
                            annotations.insert(
                                CanonicalAstId::new(ctx.file_id, ctx.boundary_id, local),
                                ctx.interner.intern(&name),
                            );
                        }
                    }
                    OwnedTypingAction::AssignFlow { lhs_slot, rhs_slot } => {
                        let Some(write) = self.assignment(arena, nid, *lhs_slot, *rhs_slot) else {
                            continue;
                        };
                        let bind_scope = if write.binding == AssignmentBinding::TargetHost {
                            graph.resolve_target_host(non_comp)
                        } else {
                            node_scope
                        };
                        has_member_write |= write.member_field(self, hdr.kind, *lhs_slot).is_some();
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
                                    context_manager: write.context_manager,
                                },
                            );
                        }
                        let Some(targets) = self.assignment_targets(arena, nid, *lhs_slot, &write)
                        else {
                            continue;
                        };
                        for (node, name) in targets {
                            if let Some(local) = ctx.ast_ids.local_of(node) {
                                let symbol = ctx.interner.intern(&name);
                                if self.scope_config.ignored_binding != Some(name.as_str())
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
            has_member_write,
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
    fn module_and_local_targets_match_the_configured_reference_list() {
        let tables = StaticSemFactTables {
            language_name: "test",
            boundary_rules: &[],
            trait_impls: &[],
            scope_rules: &[StaticScopeRule {
                name: "reference",
                node_kind: 3,
                action: StaticScopeAction::Reference {
                    name_slot: 0,
                    namespace: "Value",
                },
            }],
            typing_rules: &[StaticTypingRule {
                name: "assignment",
                node_kind: 1,
                action: StaticTypingAction::AssignFlow {
                    lhs_slot: 0,
                    rhs_slot: 1,
                },
            }],
        };
        let drv = TableDrivenSemanticDriver::new(
            Arc::new(OwnedSemFactTables::from_static(&tables, "")),
            ScopeLanguageConfig {
                module_assignments: true,
                is_identifier: |s| s.strip_prefix('$').is_some_and(identifier),
                binding_separator: Some("|"),
                parse_assignment: |site| {
                    Some(Assignment {
                        lhs: site.lhs,
                        rhs: site.rhs,
                        binding: AssignmentBinding::Local,
                        ..Default::default()
                    })
                },
                ..ScopeLanguageConfig::DEFAULT
            },
            TokenText::Static(|_| None),
        );
        for (src, count) in [
            ("$a|$b=1", 2),
            ("$a.$b=1", 0),
            ("$a,$b=1", 0),
            ("$a|$1=1", 0),
        ] {
            let mut rt = HostRuntime::new();
            rt.start_node(1, false, 0);
            rt.start_node(2, false, 0);
            for offset in [0, 3] {
                if offset > 0 {
                    rt.push_token(21, 2, 1, true);
                }
                rt.start_node(3, false, 0);
                rt.push_token(20, offset, 2, true);
                rt.finish_node();
            }
            rt.finish_node();
            rt.push_token(22, 5, 2, true);
            rt.finish_node();
            let tree = TreeSink::build(src, &rt.events, TreeSinkConfig::simple(|_| None));
            let ctx = SemanticBuildCtx {
                file_id: FileId(1),
                boundary_id: BoundaryId::ROOT,
                ast_ids: &tree.ast_ids,
                interner: &ConcurrentInterner::new(),
            };
            let module = drv.extract_module_interface(&ctx, &tree.subtree);
            let body = drv.build_body_scope_graph(&ctx, &tree.subtree);
            assert_eq!(module.exports.len(), count, "{src}");
            assert_eq!(body.graph.decls.len(), count, "{src}");
        }
    }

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
            language_name: "test",
            boundary_rules: &[],
            trait_impls: &[],
            scope_rules: SCOPE_RULES,
            typing_rules: TYPING_RULES,
        };
        let drv = TableDrivenSemanticDriver::new(
            Arc::new(OwnedSemFactTables::from_static(&tables, "")),
            ScopeLanguageConfig::DEFAULT,
            TokenText::Static(|_| None),
        );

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

        let language = lignin_base::LanguageRegistry::default()
            .register(lignin_base::LanguageKey::frontend("test"), &[], ())
            .unwrap();
        let mod_graph = drv.build_module_interface_graph(language, &ctx, &out.subtree);
        assert!(!mod_graph.graph.decls.is_empty());

        let summary = drv.extract_boundary_summary(&ctx, &out.subtree).unwrap();
        assert_eq!(summary.contributions.len(), 1);
        assert_eq!(
            summary.contributions[0].rhs_hint,
            UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Int)
        );

        let body = drv.build_body_scope_graph(&ctx, &out.subtree);
        assert!(body.has_member_write);
        assert_eq!(body.local_imports.len(), 1);
        assert_eq!(&*body.local_imports[0].specifier, "os");
        assert!(!body.graph.decls.is_empty());
        assert_eq!(body.graph.refs.len(), 1);
        let res = body
            .graph
            .resolve_ref(&body.graph.refs[0], drv.scope_config());
        assert!(matches!(res, crate::scope::Resolution::Exact(_)));
    }
}
