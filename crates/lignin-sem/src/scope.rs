//! 声明式 Scope Graphs 核心原语与专用 Rust 路径解析器（规格 04 §2, §5）

use std::collections::{BTreeMap, BTreeSet};

use lignin_base::{BoundaryId, CanonicalAstId, DeclId, Digest32, ScopeId, SymbolId};
use smallvec::SmallVec;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EdgeLabel {
    Lex,
    ClassLex,
    TargetHost,
    Pkg,
    Imp,
    StarImp,
    Exp,
    Inherit,
    Embed,
    Field,
    Method,
    Static,
    GlobalJmp,
    NonlocalJmp,
    Universe,
    Builtin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Namespace {
    Value,
    Type,
    Package,
    Label,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EntityKind {
    Module,
    Type,
    Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Visibility {
    Public,
    Internal,
    Private,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeclMeta {
    pub visibility: Visibility,
    pub entity_kind: EntityKind,
    pub assoc_scope: Option<ScopeId>,
    pub type_term: Option<crate::types::TypeTerm>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Decl {
    pub id: DeclId,
    pub scope: ScopeId,
    pub namespace: Namespace,
    pub name: SymbolId,
    pub canonical_ast_id: CanonicalAstId,
    pub meta: DeclMeta,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Ref {
    pub scope: ScopeId,
    pub namespace: Namespace,
    pub name: SymbolId,
    pub canonical_ast_id: CanonicalAstId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScopeEdge {
    pub from: ScopeId,
    pub label: EdgeLabel,
    pub to: ScopeId,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Resolution {
    Exact(DeclId),
    Ambiguous(Vec<DeclId>),
    DynamicUnknown,
    Unresolved,
    PluginFault(Box<str>),
}

/// 语言级路径合法性与遮蔽偏序配置
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeLanguageConfig {
    pub language_name: &'static str,
    pub skip_class_lex_for_nested_fn: bool,
    pub auto_deref_wrappers: Vec<crate::types::WrapperKind>,
    pub allow_labels: Vec<EdgeLabel>,
}

impl ScopeLanguageConfig {
    /// Go: LEX* PKG? UNIVERSE?
    pub fn go() -> Self {
        Self {
            language_name: "go",
            skip_class_lex_for_nested_fn: false,
            auto_deref_wrappers: vec![crate::types::WrapperKind::Ptr],
            allow_labels: vec![
                EdgeLabel::Lex,
                EdgeLabel::Pkg,
                EdgeLabel::Imp,
                EdgeLabel::Exp,
                EdgeLabel::Inherit,
                EdgeLabel::Embed,
                EdgeLabel::Field,
                EdgeLabel::Method,
                EdgeLabel::Static,
                EdgeLabel::Universe,
            ],
        }
    }

    /// Python: (GLOBAL_JMP | NONLOCAL_JMP | LEX*) STAR_IMP? BUILTIN? + CLASS_LEX 跳过
    pub fn python() -> Self {
        Self {
            language_name: "python",
            skip_class_lex_for_nested_fn: true,
            auto_deref_wrappers: vec![],
            allow_labels: vec![
                EdgeLabel::Lex,
                EdgeLabel::ClassLex,
                EdgeLabel::TargetHost,
                EdgeLabel::GlobalJmp,
                EdgeLabel::NonlocalJmp,
                EdgeLabel::Imp,
                EdgeLabel::StarImp,
                EdgeLabel::Exp,
                EdgeLabel::Inherit,
                EdgeLabel::Field,
                EdgeLabel::Method,
                EdgeLabel::Static,
                EdgeLabel::Builtin,
            ],
        }
    }

    pub fn lig() -> Self {
        Self {
            language_name: "lig",
            skip_class_lex_for_nested_fn: false,
            auto_deref_wrappers: vec![],
            allow_labels: vec![
                EdgeLabel::Lex,
                EdgeLabel::Imp,
                EdgeLabel::Exp,
                EdgeLabel::Field,
            ],
        }
    }

    /// 遮蔽偏序（数值越小优先级越高：EMPTY < IMP < STAR_IMP < LEX < BUILTIN）
    pub fn shadow_rank(&self, label: EdgeLabel) -> u8 {
        match label {
            EdgeLabel::Imp | EdgeLabel::GlobalJmp | EdgeLabel::NonlocalJmp => 1,
            EdgeLabel::StarImp => 2,
            EdgeLabel::Lex | EdgeLabel::ClassLex | EdgeLabel::TargetHost => 3,
            EdgeLabel::Pkg => 4,
            EdgeLabel::Field | EdgeLabel::Method | EdgeLabel::Static => 1,
            EdgeLabel::Embed | EdgeLabel::Inherit => 2,
            EdgeLabel::Exp => 1,
            EdgeLabel::Universe | EdgeLabel::Builtin => 5,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScopeGraph {
    pub next_scope_id: u32,
    pub next_decl_id: u32,
    pub edges: BTreeMap<ScopeId, Vec<(EdgeLabel, ScopeId)>>,
    pub decls: BTreeMap<DeclId, Decl>,
    pub decls_by_scope: BTreeMap<ScopeId, Vec<DeclId>>,
    pub refs: Vec<Ref>,
}

impl ScopeGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn new_scope(&mut self) -> ScopeId {
        let id = ScopeId(self.next_scope_id);
        self.next_scope_id += 1;
        self.edges.entry(id).or_default();
        self.decls_by_scope.entry(id).or_default();
        id
    }

    pub fn add_edge(&mut self, from: ScopeId, label: EdgeLabel, to: ScopeId) {
        self.edges.entry(from).or_default().push((label, to));
    }

    pub fn add_decl(
        &mut self,
        scope: ScopeId,
        namespace: Namespace,
        name: SymbolId,
        canonical_ast_id: CanonicalAstId,
        meta: DeclMeta,
    ) -> DeclId {
        let id = DeclId(self.next_decl_id);
        self.next_decl_id += 1;
        let decl = Decl {
            id,
            scope,
            namespace,
            name,
            canonical_ast_id,
            meta,
        };
        self.decls.insert(id, decl);
        self.decls_by_scope.entry(scope).or_default().push(id);
        id
    }

    pub fn add_ref(&mut self, r: Ref) {
        self.refs.push(r);
    }

    pub fn lookup_local(&self, scope: ScopeId, namespace: Namespace, name: SymbolId) -> Vec<DeclId> {
        self.decls_by_scope
            .get(&scope)
            .map(|ids| {
                ids.iter()
                    .copied()
                    .filter(|id| {
                        self.decls
                            .get(id)
                            .is_some_and(|d| d.namespace == namespace && d.name == name)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 专用 Rust 路径解析器（带环路检测与遮蔽偏序剪枝）
    pub fn resolve_ref(&self, r: &Ref, cfg: &ScopeLanguageConfig) -> Resolution {
        self.resolve_in_scope(r.scope, r.namespace, r.name, cfg, None)
    }

    pub fn resolve_in_scope(
        &self,
        start: ScopeId,
        namespace: Namespace,
        name: SymbolId,
        cfg: &ScopeLanguageConfig,
        allowed_override: Option<&[EdgeLabel]>,
    ) -> Resolution {
        let mut best_rank: Option<(u8, u32)> = None;
        let mut best_decls: Vec<DeclId> = Vec::new();
        let mut visited: BTreeSet<(ScopeId, u8)> = BTreeSet::new();

        // BFS 队列：(scope, max_rank_on_path, step_depth, seen_terminal)
        let mut queue = std::collections::VecDeque::new();
        queue.push_back((start, 0u8, 0u32, false));

        while let Some((scope, path_rank, depth, seen_terminal)) = queue.pop_front() {
            if !visited.insert((scope, path_rank)) {
                continue;
            }
            if let Some((br, bd)) = best_rank
                && (path_rank > br || (path_rank == br && depth > bd))
            {
                continue;
            }

            let locals = self.lookup_local(scope, namespace, name);
            if !locals.is_empty() {
                let candidate = (path_rank, depth);
                match best_rank {
                    None => {
                        best_rank = Some(candidate);
                        best_decls = locals;
                    }
                    Some(prev) if candidate < prev => {
                        best_rank = Some(candidate);
                        best_decls = locals;
                    }
                    Some(prev) if candidate == prev => {
                        for d in locals {
                            if !best_decls.contains(&d) {
                                best_decls.push(d);
                            }
                        }
                    }
                    _ => {}
                }
                continue;
            }

            if seen_terminal {
                continue;
            }

            if let Some(edges) = self.edges.get(&scope) {
                for &(label, target) in edges {
                    let allowed = match allowed_override {
                        Some(list) => list.contains(&label),
                        None => cfg.allow_labels.contains(&label),
                    };
                    if !allowed {
                        continue;
                    }
                    let next_rank = path_rank.max(cfg.shadow_rank(label));
                    let is_terminal = matches!(label, EdgeLabel::Universe | EdgeLabel::Builtin);
                    queue.push_back((target, next_rank, depth + 1, is_terminal));
                }
            }
        }

        match best_decls.len() {
            0 => Resolution::Unresolved,
            1 => Resolution::Exact(best_decls[0]),
            _ => {
                best_decls.sort();
                Resolution::Ambiguous(best_decls)
            }
        }
    }

    pub fn compute_digest(&self) -> Digest32 {
        let mut h = blake3::Hasher::new();
        h.update(b"lignin.scope_graph.v1\0");
        for (sid, edges) in &self.edges {
            h.update(&sid.0.to_le_bytes());
            h.update(&(edges.len() as u32).to_le_bytes());
            for (lbl, to) in edges {
                h.update(&[*lbl as u8]);
                h.update(&to.0.to_le_bytes());
            }
        }
        for (did, d) in &self.decls {
            h.update(&did.0.to_le_bytes());
            h.update(&d.scope.0.to_le_bytes());
            h.update(&[d.namespace as u8]);
            h.update(&d.name.0.to_le_bytes());
            h.update(&d.canonical_ast_id.file.0.to_le_bytes());
            h.update(&d.canonical_ast_id.boundary.0.to_le_bytes());
            h.update(&d.canonical_ast_id.local.0.to_le_bytes());
        }
        Digest32(*h.finalize().as_bytes())
    }
}

/// 顶层模块接口作用域图（包含 stub_entry_scopes 锚点表）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleInterfaceGraph {
    pub root_scope: ScopeId,
    pub export_scope: ScopeId,
    pub graph: ScopeGraph,
    pub stub_entry_scopes: BTreeMap<BoundaryId, ScopeId>,
    pub interface_digest: Digest32,
}

impl ModuleInterfaceGraph {
    pub fn empty() -> Self {
        let mut g = ScopeGraph::new();
        let root_scope = g.new_scope();
        let export_scope = g.new_scope();
        g.add_edge(root_scope, EdgeLabel::Exp, export_scope);
        let interface_digest = g.compute_digest();
        Self {
            root_scope,
            export_scope,
            graph: g,
            stub_entry_scopes: BTreeMap::new(),
            interface_digest,
        }
    }
}

/// Layer 2a 纯局部未决议接口贡献摘要（稀疏过滤：仅 has_self_attr_write == true 块）
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct BoundaryInterfaceSummary {
    pub contributions: Box<[UnresolvedAttrContribution]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UnresolvedAttrContribution {
    pub attr_name: SymbolId,
    pub rhs_hint: UnresolvedTypeHint,
    pub site: CanonicalAstId,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum UnresolvedTypeHint {
    ParamRef(u16),
    UnresolvedCtorPath(SmallVec<[SymbolId; 4]>),
    ExplicitAnnotation(Box<str>),
    Dynamic,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RawModuleInterface {
    pub exports: Vec<(SymbolId, Namespace, EntityKind, CanonicalAstId)>,
    pub imports: Vec<(SymbolId, u8)>,
    pub stub_boundaries: Vec<BoundaryId>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BodyScopeGraph {
    pub boundary_id: BoundaryId,
    pub entry_port: ScopeId,
    pub graph: ScopeGraph,
    pub stub_entry_scopes: BTreeMap<BoundaryId, ScopeId>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedBody {
    pub boundary_id: BoundaryId,
    pub resolutions: BTreeMap<CanonicalAstId, Resolution>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_base::{FileId, LocalNodeIndex};

    fn ast_id(local: u32) -> CanonicalAstId {
        CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(local))
    }

    #[test]
    fn scope_graph_shadowing_and_cycle_safe() {
        let mut g = ScopeGraph::new();
        let outer = g.new_scope();
        let inner = g.new_scope();
        g.add_edge(inner, EdgeLabel::Lex, outer);
        g.add_edge(outer, EdgeLabel::Lex, inner); // intentional cycle

        let x = SymbolId(1);
        let d_outer = g.add_decl(
            outer,
            Namespace::Value,
            x,
            ast_id(1),
            DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Value,
                assoc_scope: None,
                type_term: None,
            },
        );
        let d_inner = g.add_decl(
            inner,
            Namespace::Value,
            x,
            ast_id(2),
            DeclMeta {
                visibility: Visibility::Private,
                entity_kind: EntityKind::Value,
                assoc_scope: None,
                type_term: None,
            },
        );

        let r_inner = Ref {
            scope: inner,
            namespace: Namespace::Value,
            name: x,
            canonical_ast_id: ast_id(3),
        };
        assert_eq!(g.resolve_ref(&r_inner, &ScopeLanguageConfig::go()), Resolution::Exact(d_inner));

        // Missing symbol terminates cleanly despite cycle
        let r_missing = Ref {
            scope: inner,
            namespace: Namespace::Value,
            name: SymbolId(99),
            canonical_ast_id: ast_id(4),
        };
        assert_eq!(g.resolve_ref(&r_missing, &ScopeLanguageConfig::go()), Resolution::Unresolved);

        // From outer resolves to outer decl
        let r_outer = Ref {
            scope: outer,
            namespace: Namespace::Value,
            name: x,
            canonical_ast_id: ast_id(5),
        };
        assert_eq!(g.resolve_ref(&r_outer, &ScopeLanguageConfig::python()), Resolution::Exact(d_outer));
    }

    #[test]
    fn go_pkg_and_universe_resolution() {
        let mut g = ScopeGraph::new();
        let file_s = g.new_scope();
        let pkg_s = g.new_scope();
        let uni_s = g.new_scope();
        g.add_edge(file_s, EdgeLabel::Pkg, pkg_s);
        g.add_edge(pkg_s, EdgeLabel::Universe, uni_s);

        let sibling = SymbolId(10);
        let builtin = SymbolId(11);
        let d_sib = g.add_decl(
            pkg_s,
            Namespace::Value,
            sibling,
            ast_id(1),
            DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Value,
                assoc_scope: None,
                type_term: None,
            },
        );
        let d_bi = g.add_decl(
            uni_s,
            Namespace::Value,
            builtin,
            ast_id(2),
            DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Type,
                assoc_scope: None,
                type_term: None,
            },
        );
        let cfg = ScopeLanguageConfig::go();
        assert_eq!(
            g.resolve_in_scope(file_s, Namespace::Value, sibling, &cfg, None),
            Resolution::Exact(d_sib)
        );
        assert_eq!(
            g.resolve_in_scope(file_s, Namespace::Value, builtin, &cfg, None),
            Resolution::Exact(d_bi)
        );
    }
}
