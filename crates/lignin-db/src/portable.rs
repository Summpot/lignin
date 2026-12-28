//! Relocatable SCC interfaces. Scope and declaration ordinals are local to the
//! graph. File identities, interned strings and contribution hints are relocated
//! when an entry is loaded into a new workspace.
use crate::{SerializedTypeTerm, VfsPath, VfsSnapshot};
use lignin_base::{
    BoundaryId, CanonicalAstId, ConcurrentInterner, Digest32, FileId, LocalNodeIndex, ScopeId,
};
use lignin_sem::{
    BoundaryInterfaceSummary, BuiltinTypeKind, DeclMeta, EdgeLabel, EntityKind,
    ModuleInterfaceGraph, Namespace, ScopeGraph, ScopeTag, UnresolvedAttrContribution,
    UnresolvedTypeHint, Visibility,
};
use rkyv::{Archive, Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Archive, Serialize, Deserialize)]
enum Hint {
    Param(u16),
    Path(Vec<String>),
    Annotation(String),
    Literal(BuiltinTypeKind),
    Dynamic,
}

#[derive(Clone, Debug, PartialEq, Eq, Archive, Serialize, Deserialize)]
pub struct Contribution {
    name: String,
    hint: Hint,
    local: u32,
}

pub(crate) fn contributions(
    summary: Option<BoundaryInterfaceSummary>,
    strings: &ConcurrentInterner,
) -> Vec<Contribution> {
    let Some(s) = summary else { return Vec::new() };
    s.contributions
        .iter()
        .map(|c| Contribution {
            name: strings.resolve(c.attr_name).to_string(),
            local: c.site.local.0,
            hint: match &c.rhs_hint {
                UnresolvedTypeHint::ParamRef(p) => Hint::Param(*p),
                UnresolvedTypeHint::UnresolvedCtorPath(parts) => Hint::Path(
                    parts
                        .iter()
                        .map(|&s| strings.resolve(s).to_string())
                        .collect(),
                ),
                UnresolvedTypeHint::ExplicitAnnotation(s) => Hint::Annotation(s.to_string()),
                UnresolvedTypeHint::BuiltinLiteral(t) => Hint::Literal(*t),
                UnresolvedTypeHint::Dynamic => Hint::Dynamic,
            },
        })
        .collect()
}

pub(crate) fn summary(
    rows: &[Contribution],
    file: FileId,
    boundary: BoundaryId,
    strings: &ConcurrentInterner,
) -> Option<BoundaryInterfaceSummary> {
    if rows.is_empty() {
        return None;
    }
    Some(BoundaryInterfaceSummary {
        contributions: rows
            .iter()
            .map(|row| UnresolvedAttrContribution {
                attr_name: strings.intern(&row.name),
                site: CanonicalAstId::new(file, boundary, LocalNodeIndex(row.local)),
                rhs_hint: match &row.hint {
                    Hint::Param(p) => UnresolvedTypeHint::ParamRef(*p),
                    Hint::Path(parts) => UnresolvedTypeHint::UnresolvedCtorPath(
                        parts.iter().map(|s| strings.intern(s)).collect(),
                    ),
                    Hint::Annotation(s) => {
                        UnresolvedTypeHint::ExplicitAnnotation(s.as_str().into())
                    }
                    Hint::Literal(t) => UnresolvedTypeHint::BuiltinLiteral(*t),
                    Hint::Dynamic => UnresolvedTypeHint::Dynamic,
                },
            })
            .collect(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Archive, Serialize, Deserialize)]
enum Source {
    Path(String),
    GoUniverse,
    PythonBuiltins,
}

#[derive(Clone, Debug, PartialEq, Eq, Archive, Serialize, Deserialize)]
struct Binding {
    scope: u32,
    ns: Namespace,
    name: String,
    file: Source,
    boundary: u64,
    local: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Archive, Serialize, Deserialize)]
struct Declaration {
    binding: Binding,
    visibility: Visibility,
    kind: EntityKind,
    associated: Option<u32>,
    membership: Option<EdgeLabel>,
    term: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Archive, Serialize, Deserialize)]
pub struct Module {
    path: String,
    root: u32,
    export: u32,
    digest: [u8; 32],
    scopes: Vec<Option<ScopeTag>>,
    edges: Vec<(u32, EdgeLabel, u32)>,
    declarations: Vec<Declaration>,
    references: Vec<Binding>,
    stub_entry_scopes: Vec<(u64, u32)>,
    owners: Vec<(u32, u32)>,
    types: Vec<SerializedTypeTerm>,
}

impl Module {
    pub fn pack(
        file: FileId,
        m: &ModuleInterfaceGraph,
        vfs: &VfsSnapshot,
        symbols: &ConcurrentInterner,
    ) -> Option<Self> {
        let g = &m.graph;
        let binding = |scope: ScopeId, ns, name, ast: CanonicalAstId| {
            Some(Binding {
                scope: scope.0,
                ns,
                name: symbols.resolve(name).to_string(),
                file: match ast.file {
                    lignin_sem::scope::GO_UNIVERSE_FILE => Source::GoUniverse,
                    lignin_sem::scope::PYTHON_BUILTINS_FILE => Source::PythonBuiltins,
                    f => Source::Path(vfs.entry(f)?.path.as_str().to_string()),
                },
                boundary: ast.boundary.0,
                local: ast.local.0,
            })
        };
        let mut types = Vec::new();
        Some(Self {
            path: vfs.entry(file)?.path.as_str().to_owned(),
            root: m.root_scope.0,
            export: m.export_scope.0,
            digest: m.interface_digest.0,
            scopes: (0..g.next_scope_id)
                .map(|id| g.scope_tags.get(&ScopeId(id)).copied())
                .collect(),
            edges: g
                .edges
                .iter()
                .flat_map(|(id, edges)| edges.iter().map(move |(edge, to)| (id.0, *edge, to.0)))
                .collect(),
            declarations: g
                .decls
                .values()
                .map(|d| {
                    Some(Declaration {
                        binding: binding(d.scope, d.namespace, d.name, d.canonical_ast_id)?,
                        visibility: d.meta.visibility,
                        kind: d.meta.entity_kind,
                        associated: d.meta.assoc_scope.map(|s| s.0),
                        membership: g.decl_member_edges.get(&d.id).copied(),
                        term: d
                            .meta
                            .type_term
                            .as_ref()
                            .map(|t| SerializedTypeTerm::intern_from_type_term(t, &mut types)),
                    })
                })
                .collect::<Option<_>>()?,
            references: g
                .refs
                .iter()
                .map(|r| binding(r.scope, r.namespace, r.name, r.canonical_ast_id))
                .collect::<Option<_>>()?,
            owners: m.function_owners.iter().map(|(s, d)| (s.0, d.0)).collect(),
            stub_entry_scopes: m
                .stub_entry_scopes
                .iter()
                .map(|(bid, scope)| (bid.0, scope.0))
                .collect(),
            types,
        })
    }

    pub fn relocate(
        &self,
        vfs: &VfsSnapshot,
        symbols: &ConcurrentInterner,
    ) -> Option<(FileId, std::sync::Arc<ModuleInterfaceGraph>)> {
        let file = vfs.file_id(&VfsPath::new(&self.path))?;
        let mut g = ScopeGraph::new();
        for tag in &self.scopes {
            if let Some(t) = tag {
                g.new_tagged_scope(*t);
            } else {
                g.new_scope();
            }
        }
        let scope = |id: u32| ((id as usize) < self.scopes.len()).then_some(ScopeId(id));
        let relocate = |b: &Binding| {
            Some(lignin_sem::Ref {
                scope: scope(b.scope)?,
                namespace: b.ns,
                name: symbols.intern(&b.name),
                canonical_ast_id: CanonicalAstId::new(
                    match &b.file {
                        Source::Path(p) => vfs.file_id(&VfsPath::new(p))?,
                        Source::GoUniverse => lignin_sem::scope::GO_UNIVERSE_FILE,
                        Source::PythonBuiltins => lignin_sem::scope::PYTHON_BUILTINS_FILE,
                    },
                    BoundaryId(b.boundary),
                    LocalNodeIndex(b.local),
                ),
            })
        };
        for &(from, label, to) in &self.edges {
            g.add_edge(scope(from)?, label, scope(to)?);
        }
        for d in &self.declarations {
            let b = relocate(&d.binding)?;
            let id = g.add_decl(
                b.scope,
                b.namespace,
                b.name,
                b.canonical_ast_id,
                DeclMeta {
                    visibility: d.visibility,
                    entity_kind: d.kind,
                    assoc_scope: match d.associated {
                        Some(s) => Some(scope(s)?),
                        None => None,
                    },
                    type_term: d
                        .term
                        .map(|i| SerializedTypeTerm::decode_from_arena(i, &self.types)),
                },
            );
            if let Some(tag) = d.membership {
                g.decl_member_edges.insert(id, tag);
            }
        }
        for r in &self.references {
            g.add_ref(relocate(r)?);
        }
        let mut stub_entry_scopes = BTreeMap::new();
        for &(id, s) in &self.stub_entry_scopes {
            stub_entry_scopes.insert(BoundaryId(id), scope(s)?);
        }
        Some((
            file,
            std::sync::Arc::new(ModuleInterfaceGraph {
                root_scope: scope(self.root)?,
                export_scope: scope(self.export)?,
                graph: g,
                stub_entry_scopes,
                function_owners: self
                    .owners
                    .iter()
                    .map(|&(s, d)| (ScopeId(s), lignin_base::DeclId(d)))
                    .collect(),
                interface_digest: Digest32(self.digest),
            }),
        ))
    }
}
