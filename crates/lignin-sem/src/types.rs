//! Member lookup through type scopes, bounded type terms and lexical type narrowing.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::RwLock;

use lignin_base::{
    BoundaryId, CanonicalUnitKey, DeclId, LocalNodeIndex, ScopeId, SymbolId, TypeTermDigest128,
    TypeTermId,
};

use crate::scope::{EdgeLabel, EntityKind, Namespace, Resolution, ScopeGraph, ScopeLanguageConfig};

pub const MAX_TYPE_TERM_DEPTH: u8 = 16;
pub const MAX_TYPE_TERM_NODES: usize = 64;
pub const MAX_UNION_ARITY: usize = 16;
pub const MAX_FUNCTOR_TYPE_DEPTH: u8 = 8;
pub const MAX_FUNCTOR_NEW_TERMS_PER_SCC_EVAL: usize = 50_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WrapperKind {
    Ptr,
    Ref,
    Optional,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TypeTerm {
    Nominal {
        type_decl: DeclId,
        args: Box<[TypeTerm]>,
    },
    Wrapper {
        kind: WrapperKind,
        inner: Box<TypeTerm>,
    },
    Callable {
        params: Box<[TypeTerm]>,
        ret: Box<TypeTerm>,
    },
    TypeParam(DeclId),
    Union(Box<[TypeTerm]>),
    Dynamic,
}

impl TypeTerm {
    fn resident_bytes(&self) -> usize {
        size_of::<Self>()
            + match self {
                Self::Nominal { args, .. } | Self::Union(args) => {
                    args.iter().map(Self::resident_bytes).sum()
                }
                Self::Wrapper { inner, .. } => inner.resident_bytes(),
                Self::Callable { params, ret } => {
                    ret.resident_bytes() + params.iter().map(Self::resident_bytes).sum::<usize>()
                }
                _ => 0,
            }
    }
    fn has_workspace_decl(&self) -> bool {
        match self {
            Self::Nominal { type_decl, args } => {
                type_decl.0 >= 0x8000_0000 || args.iter().any(Self::has_workspace_decl)
            }
            Self::TypeParam(type_decl) => type_decl.0 >= 0x8000_0000,
            Self::Wrapper { inner, .. } => inner.has_workspace_decl(),
            Self::Union(terms) => terms.iter().any(Self::has_workspace_decl),
            Self::Callable { params, ret } => {
                ret.has_workspace_decl() || params.iter().any(Self::has_workspace_decl)
            }
            Self::Dynamic => false,
        }
    }

    /// Computes a deterministic 128-bit structural digest using the current declaration IDs.
    pub fn digest128(&self) -> TypeTermDigest128 {
        let mut h = blake3::Hasher::new();
        h.update(b"lignin.typeterm.v1\0");
        self.hash_into(&mut h);
        let out = h.finalize();
        let mut d = [0u8; 16];
        d.copy_from_slice(&out.as_bytes()[..16]);
        TypeTermDigest128(d)
    }

    fn hash_into(&self, h: &mut blake3::Hasher) {
        match self {
            TypeTerm::Nominal { type_decl, args } => {
                h.update(&[1]);
                h.update(&type_decl.0.to_le_bytes());
                h.update(&(args.len() as u32).to_le_bytes());
                for a in args.iter() {
                    a.hash_into(h);
                }
            }
            TypeTerm::Wrapper { kind, inner } => {
                h.update(&[2, *kind as u8]);
                inner.hash_into(h);
            }
            TypeTerm::Callable { params, ret } => {
                h.update(&[3]);
                h.update(&(params.len() as u32).to_le_bytes());
                for p in params.iter() {
                    p.hash_into(h);
                }
                ret.hash_into(h);
            }
            TypeTerm::TypeParam(d) => {
                h.update(&[4]);
                h.update(&d.0.to_le_bytes());
            }
            TypeTerm::Union(elems) => {
                h.update(&[5]);
                h.update(&(elems.len() as u32).to_le_bytes());
                for e in elems.iter() {
                    e.hash_into(h);
                }
            }
            TypeTerm::Dynamic => {
                h.update(&[0]);
            }
        }
    }

    /// Computes a digest stable across processes and threads by identifying declarations with
    /// `(CanonicalUnitKey, BoundaryId, LocalNodeIndex)`.
    pub fn digest128_canonical<F>(&self, decl_key: &F) -> TypeTermDigest128
    where
        F: Fn(DeclId) -> (CanonicalUnitKey, BoundaryId, LocalNodeIndex),
    {
        let mut h = blake3::Hasher::new();
        h.update(b"lignin.typeterm.canonical.v1\0");
        self.hash_canonical_into(&mut h, decl_key);
        let out = h.finalize();
        let mut d = [0u8; 16];
        d.copy_from_slice(&out.as_bytes()[..16]);
        TypeTermDigest128(d)
    }

    fn hash_canonical_into<F>(&self, h: &mut blake3::Hasher, decl_key: &F)
    where
        F: Fn(DeclId) -> (CanonicalUnitKey, BoundaryId, LocalNodeIndex),
    {
        match self {
            TypeTerm::Nominal { type_decl, args } => {
                let (unit, bid, local) = decl_key(*type_decl);
                h.update(&[1]);
                h.update(unit.as_str().as_bytes());
                h.update(b"\0");
                h.update(&bid.0.to_le_bytes());
                h.update(&local.0.to_le_bytes());
                h.update(&(args.len() as u32).to_le_bytes());
                for a in args.iter() {
                    a.hash_canonical_into(h, decl_key);
                }
            }
            TypeTerm::Wrapper { kind, inner } => {
                h.update(&[2, *kind as u8]);
                inner.hash_canonical_into(h, decl_key);
            }
            TypeTerm::Callable { params, ret } => {
                h.update(&[3]);
                h.update(&(params.len() as u32).to_le_bytes());
                for p in params.iter() {
                    p.hash_canonical_into(h, decl_key);
                }
                ret.hash_canonical_into(h, decl_key);
            }
            TypeTerm::TypeParam(d) => {
                let (unit, bid, local) = decl_key(*d);
                h.update(&[4]);
                h.update(unit.as_str().as_bytes());
                h.update(b"\0");
                h.update(&bid.0.to_le_bytes());
                h.update(&local.0.to_le_bytes());
            }
            TypeTerm::Union(elems) => {
                let mut child_digests: Vec<TypeTermDigest128> = elems
                    .iter()
                    .map(|e| e.digest128_canonical(decl_key))
                    .collect();
                child_digests.sort();
                child_digests.dedup();
                h.update(&[5]);
                h.update(&(child_digests.len() as u32).to_le_bytes());
                for cd in child_digests {
                    h.update(&cd.0);
                }
            }
            TypeTerm::Dynamic => {
                h.update(&[0]);
            }
        }
    }

    /// Bounds type growth by limiting depth, node count, union size and repeated constructors.
    /// Widening preserves the outer nominal type.
    pub fn normalize_bounded(&self, max_depth: u8) -> TypeTerm {
        let mut nodes_used = 0usize;
        let mut ancestors = BTreeSet::new();
        self.norm_inner(0, max_depth, &mut nodes_used, &mut ancestors)
    }

    fn norm_inner(
        &self,
        depth: u8,
        max_depth: u8,
        nodes_used: &mut usize,
        ancestors: &mut BTreeSet<DeclId>,
    ) -> TypeTerm {
        if depth >= max_depth || *nodes_used >= MAX_TYPE_TERM_NODES {
            // At the depth or node limit, retain the nominal constructor and widen its arguments
            // to `Dynamic`.
            if let TypeTerm::Nominal { type_decl, args } = self {
                return TypeTerm::Nominal {
                    type_decl: *type_decl,
                    args: args
                        .iter()
                        .map(|_| TypeTerm::Dynamic)
                        .collect::<Vec<_>>()
                        .into_boxed_slice(),
                };
            }
            return TypeTerm::Dynamic;
        }
        *nodes_used += 1;
        match self {
            TypeTerm::Nominal { type_decl, args } => {
                // Stop recursive expansion by widening inner type arguments to `Dynamic`.
                if !ancestors.insert(*type_decl) {
                    return TypeTerm::Nominal {
                        type_decl: *type_decl,
                        args: args
                            .iter()
                            .map(|_| TypeTerm::Dynamic)
                            .collect::<Vec<_>>()
                            .into_boxed_slice(),
                    };
                }
                let norm_args = args
                    .iter()
                    .map(|a| a.norm_inner(depth + 1, max_depth, nodes_used, ancestors))
                    .collect::<Vec<_>>()
                    .into_boxed_slice();
                ancestors.remove(type_decl);
                TypeTerm::Nominal {
                    type_decl: *type_decl,
                    args: norm_args,
                }
            }
            TypeTerm::Wrapper { kind, inner } => TypeTerm::Wrapper {
                kind: *kind,
                inner: Box::new(inner.norm_inner(depth + 1, max_depth, nodes_used, ancestors)),
            },
            TypeTerm::Callable { params, ret } => TypeTerm::Callable {
                params: params
                    .iter()
                    .map(|p| p.norm_inner(depth + 1, max_depth, nodes_used, ancestors))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
                ret: Box::new(ret.norm_inner(depth + 1, max_depth, nodes_used, ancestors)),
            },
            TypeTerm::TypeParam(d) => TypeTerm::TypeParam(*d),
            TypeTerm::Union(elems) => {
                // Flatten and deduplicate unions. Widen to `Dynamic` above `MAX_UNION_ARITY`.
                let mut set = BTreeSet::new();
                for e in elems.iter() {
                    let ne = e.norm_inner(depth + 1, max_depth, nodes_used, ancestors);
                    if let TypeTerm::Union(sub) = ne {
                        for se in sub {
                            set.insert(se);
                            if set.len() > MAX_UNION_ARITY {
                                return TypeTerm::Dynamic;
                            }
                        }
                    } else {
                        set.insert(ne);
                        if set.len() > MAX_UNION_ARITY {
                            return TypeTerm::Dynamic;
                        }
                    }
                }
                if set.is_empty() {
                    return TypeTerm::Dynamic;
                }
                if set.len() == 1 {
                    return set.into_iter().next().unwrap();
                }
                TypeTerm::Union(set.into_iter().collect::<Vec<_>>().into_boxed_slice())
            }
            TypeTerm::Dynamic => TypeTerm::Dynamic,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct TypeInternerInner {
    resident: usize,
    decl_by_key: BTreeMap<(CanonicalUnitKey, BoundaryId, LocalNodeIndex), DeclId>,
    decl_keys: Vec<(CanonicalUnitKey, BoundaryId, LocalNodeIndex)>,
    by_digest: BTreeMap<TypeTermDigest128, TypeTermId>,
    terms: Vec<(TypeTerm, TypeTermDigest128)>,
}

/// Thread-safe type interner with increasing IDs and cached `TypeTermDigest128` values.
#[derive(Debug, Default)]
pub struct TypeInterner {
    inner: RwLock<TypeInternerInner>,
}

impl Clone for TypeInterner {
    fn clone(&self) -> Self {
        let g = self.inner.read().unwrap();
        Self {
            inner: RwLock::new(g.clone()),
        }
    }
}

impl TypeInterner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Workspace type declarations live in a separate domain from block-local
    /// graph ordinals. Only their canonical keys may cross a cache boundary.
    pub fn declaration(&self, key: (CanonicalUnitKey, BoundaryId, LocalNodeIndex)) -> DeclId {
        let mut g = self.inner.write().unwrap();
        if let Some(id) = g.decl_by_key.get(&key) {
            return *id;
        }
        let id = DeclId(0x8000_0000 | g.decl_keys.len() as u32);
        g.resident += 2 * (size_of_val(&key) + key.0.0.len()) + size_of::<DeclId>();
        g.decl_keys.push(key.clone());
        g.decl_by_key.insert(key, id);
        id
    }

    pub fn declaration_key(
        &self,
        id: DeclId,
    ) -> Option<(CanonicalUnitKey, BoundaryId, LocalNodeIndex)> {
        let index = id.0.checked_sub(0x8000_0000)? as usize;
        self.inner.read().unwrap().decl_keys.get(index).cloned()
    }

    pub fn resident_bytes(&self) -> usize {
        self.inner.read().unwrap().resident
    }

    pub fn intern(&self, term: TypeTerm) -> TypeTermId {
        let bounded = term.normalize_bounded(MAX_TYPE_TERM_DEPTH);
        let digest = if bounded.has_workspace_decl() {
            bounded.digest128_canonical(&|id| {
                self.declaration_key(id).unwrap_or_else(|| {
                    (
                        CanonicalUnitKey::new("\0block"),
                        BoundaryId::ROOT,
                        LocalNodeIndex(id.0),
                    )
                })
            })
        } else {
            bounded.digest128()
        };
        if let Some(&id) = self.inner.read().unwrap().by_digest.get(&digest) {
            return id;
        }
        let mut g = self.inner.write().unwrap();
        if let Some(&id) = g.by_digest.get(&digest) {
            return id;
        }
        let id = TypeTermId(g.terms.len() as u32);
        g.resident +=
            bounded.resident_bytes() + 2 * size_of::<TypeTermDigest128>() + size_of::<TypeTermId>();
        g.terms.push((bounded, digest));
        g.by_digest.insert(digest, id);
        id
    }

    pub fn intern_canonical<F>(&self, term: TypeTerm, decl_key: &F) -> TypeTermId
    where
        F: Fn(DeclId) -> (CanonicalUnitKey, BoundaryId, LocalNodeIndex),
    {
        let bounded = term.normalize_bounded(MAX_TYPE_TERM_DEPTH);
        let digest = bounded.digest128_canonical(decl_key);
        if let Some(&id) = self.inner.read().unwrap().by_digest.get(&digest) {
            return id;
        }
        let mut g = self.inner.write().unwrap();
        if let Some(&id) = g.by_digest.get(&digest) {
            return id;
        }
        let id = TypeTermId(g.terms.len() as u32);
        g.resident +=
            bounded.resident_bytes() + 2 * size_of::<TypeTermDigest128>() + size_of::<TypeTermId>();
        g.terms.push((bounded, digest));
        g.by_digest.insert(digest, id);
        id
    }

    pub fn term(&self, id: TypeTermId) -> Option<TypeTerm> {
        self.inner
            .read()
            .unwrap()
            .terms
            .get(id.0 as usize)
            .map(|(t, _)| t.clone())
    }

    pub fn digest(&self, id: TypeTermId) -> Option<TypeTermDigest128> {
        self.inner
            .read()
            .unwrap()
            .terms
            .get(id.0 as usize)
            .map(|(_, d)| *d)
    }

    pub fn len(&self) -> usize {
        self.inner.read().unwrap().terms.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A resolved member row ready for monotonic Datalog equijoins.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EffectiveTypeMember {
    pub type_decl: DeclId,
    pub member_name: SymbolId,
    pub target_decl: DeclId,
    pub status: u8,
}

/// Selects the lookup scope based on whether the receiver is a module, type or value.
pub fn resolve_member_access(
    graph: &ScopeGraph,
    lhs_decl: DeclId,
    member_name: SymbolId,
    cfg: &ScopeLanguageConfig,
) -> Resolution {
    let Some(decl) = graph.decls.get(&lhs_decl) else {
        return Resolution::Unresolved;
    };
    match decl.meta.entity_kind {
        EntityKind::Module => {
            let Some(assoc) = decl.meta.assoc_scope else {
                return Resolution::Unresolved;
            };
            let val = graph.resolve_in_scope(
                assoc,
                Namespace::Value,
                member_name,
                cfg,
                Some(&[EdgeLabel::Exp]),
            );
            if !matches!(val, Resolution::Unresolved) {
                return val;
            }
            graph.resolve_in_scope(
                assoc,
                Namespace::Type,
                member_name,
                cfg,
                Some(&[EdgeLabel::Exp]),
            )
        }
        EntityKind::Type => {
            let Some(assoc) = decl.meta.assoc_scope else {
                return Resolution::Unresolved;
            };
            graph.resolve_in_scope(
                assoc,
                Namespace::Value,
                member_name,
                cfg,
                Some(&[
                    EdgeLabel::Static,
                    EdgeLabel::Method,
                    EdgeLabel::Embed,
                    EdgeLabel::Inherit,
                ]),
            )
        }
        EntityKind::Value => {
            let Some(ty) = &decl.meta.type_term else {
                return Resolution::DynamicUnknown;
            };
            let mut cur = ty;
            // Transparently dereference configured wrappers, such as Go's `*User`.
            while let TypeTerm::Wrapper { kind, inner } = cur {
                if cfg.auto_deref_wrappers.contains(kind) {
                    cur = inner;
                } else {
                    break;
                }
            }
            match cur {
                TypeTerm::Nominal { type_decl, .. } => {
                    let Some(td) = graph.decls.get(type_decl) else {
                        return Resolution::Unresolved;
                    };
                    let Some(assoc) = td.meta.assoc_scope else {
                        return Resolution::Unresolved;
                    };
                    graph.resolve_in_scope(
                        assoc,
                        Namespace::Value,
                        member_name,
                        cfg,
                        Some(&[
                            EdgeLabel::Field,
                            EdgeLabel::Method,
                            EdgeLabel::Embed,
                            EdgeLabel::Inherit,
                        ]),
                    )
                }
                TypeTerm::Dynamic => Resolution::DynamicUnknown,
                _ => Resolution::Unresolved,
            }
        }
    }
}

/// Resolves a member using the nearest valid type refinement along the lexical scope chain.
pub fn resolve_member_access_in_scope(
    graph: &ScopeGraph,
    scope: ScopeId,
    lhs_decl: DeclId,
    member_name: SymbolId,
    cfg: &ScopeLanguageConfig,
    narrowing: Option<&NarrowingScopeTracker>,
) -> Resolution {
    if let Some(tracker) = narrowing
        && let Some(ty) = tracker.narrowed_type_in_graph(graph, scope, lhs_decl)
    {
        return resolve_member_on_type(graph, ty, member_name, cfg);
    }
    resolve_member_access(graph, lhs_decl, member_name, cfg)
}

fn resolve_member_on_type(
    graph: &ScopeGraph,
    ty: &TypeTerm,
    member_name: SymbolId,
    cfg: &ScopeLanguageConfig,
) -> Resolution {
    let mut cur = ty;
    while let TypeTerm::Wrapper { kind, inner } = cur {
        if cfg.auto_deref_wrappers.contains(kind) {
            cur = inner;
        } else {
            break;
        }
    }
    match cur {
        TypeTerm::Nominal { type_decl, .. } => {
            let Some(td) = graph.decls.get(type_decl) else {
                return Resolution::Unresolved;
            };
            let Some(assoc) = td.meta.assoc_scope else {
                return Resolution::Unresolved;
            };
            graph.resolve_in_scope(
                assoc,
                Namespace::Value,
                member_name,
                cfg,
                Some(&[
                    EdgeLabel::Field,
                    EdgeLabel::Method,
                    EdgeLabel::Embed,
                    EdgeLabel::Inherit,
                ]),
            )
        }
        TypeTerm::Dynamic => Resolution::DynamicUnknown,
        _ => Resolution::Unresolved,
    }
}

/// Builds the effective member table for Datalog joins by resolving inheritance and embedding
/// precedence and expanding automatically dereferenced types.
pub fn build_effective_type_members(
    graph: &ScopeGraph,
    cfg: &ScopeLanguageConfig,
) -> Vec<EffectiveTypeMember> {
    let mut out = Vec::new();
    for (&type_decl, decl) in &graph.decls {
        if decl.meta.entity_kind != EntityKind::Type {
            continue;
        }
        let Some(assoc) = decl.meta.assoc_scope else {
            continue;
        };
        let mut names = BTreeSet::new();
        let mut visited = BTreeSet::new();
        let mut stack = vec![assoc];
        while let Some(sc) = stack.pop() {
            if !visited.insert(sc) {
                continue;
            }
            if let Some(dids) = graph.decls_by_scope.get(&sc) {
                for did in dids {
                    if let Some(d) = graph.decls.get(did)
                        && d.namespace == Namespace::Value
                    {
                        names.insert(d.name);
                        // Include members of an embedded type behind an automatically
                        // dereferenced wrapper, such as Go's `*Base`.
                        if graph.decl_member_edges.get(did) == Some(&EdgeLabel::Embed)
                            && let Some(ty) = &d.meta.type_term
                        {
                            let mut cur = ty;
                            while let TypeTerm::Wrapper { kind, inner } = cur {
                                if cfg.auto_deref_wrappers.contains(kind) {
                                    cur = inner;
                                } else {
                                    break;
                                }
                            }
                            if let TypeTerm::Nominal {
                                type_decl: emb_td, ..
                            } = cur
                                && let Some(emb_assoc) =
                                    graph.decls.get(emb_td).and_then(|ed| ed.meta.assoc_scope)
                            {
                                stack.push(emb_assoc);
                            }
                        }
                    }
                }
            }
            if let Some(edges) = graph.edges.get(&sc) {
                for &(lbl, to) in edges {
                    if matches!(lbl, EdgeLabel::Embed | EdgeLabel::Inherit) {
                        stack.push(to);
                    }
                }
            }
        }
        for mname in names {
            let res = graph.resolve_in_scope(
                assoc,
                Namespace::Value,
                mname,
                cfg,
                Some(&[
                    EdgeLabel::Field,
                    EdgeLabel::Method,
                    EdgeLabel::Static,
                    EdgeLabel::Embed,
                    EdgeLabel::Inherit,
                ]),
            );
            match res {
                Resolution::Exact(target) => {
                    let is_direct = graph
                        .lookup_local(assoc, Namespace::Value, mname)
                        .contains(&target);
                    out.push(EffectiveTypeMember {
                        type_decl,
                        member_name: mname,
                        target_decl: target,
                        status: if is_direct { 0 } else { 1 },
                    });
                }
                Resolution::Ambiguous(targets) => {
                    for target in targets {
                        out.push(EffectiveTypeMember {
                            type_decl,
                            member_name: mname,
                            target_decl: target,
                            status: 2,
                        });
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// Limits new type terms produced by functors during one evaluation of a recursive strongly
/// connected component (SCC).
#[derive(Clone, Debug)]
pub struct FunctorBudget {
    pub created: usize,
    pub max_terms: usize,
    pub exceeded: bool,
    pub seen_terms: BTreeSet<TypeTermDigest128>,
}

impl Default for FunctorBudget {
    fn default() -> Self {
        Self {
            created: 0,
            max_terms: MAX_FUNCTOR_NEW_TERMS_PER_SCC_EVAL,
            exceeded: false,
            seen_terms: BTreeSet::new(),
        }
    }
}

impl FunctorBudget {
    pub fn reset(&mut self) {
        self.created = 0;
        self.exceeded = false;
        self.seen_terms.clear();
    }

    #[inline]
    pub fn consume(&mut self) -> bool {
        if self.created >= self.max_terms {
            self.exceeded = true;
            return false;
        }
        self.created += 1;
        true
    }

    /// Charges each distinct type digest only once per SCC evaluation.
    #[inline]
    pub fn record_term(&mut self, term: &TypeTerm) -> bool {
        let d = term.digest128();
        if self.seen_terms.contains(&d) {
            return true;
        }
        if self.created >= self.max_terms {
            self.exceeded = true;
            return false;
        }
        self.seen_terms.insert(d);
        self.created += 1;
        true
    }
}

fn substitute_type_params(term: &TypeTerm, subst: &BTreeMap<DeclId, TypeTerm>) -> TypeTerm {
    match term {
        TypeTerm::TypeParam(d) => subst.get(d).cloned().unwrap_or(TypeTerm::Dynamic),
        TypeTerm::Nominal { type_decl, args } => TypeTerm::Nominal {
            type_decl: *type_decl,
            args: args
                .iter()
                .map(|a| substitute_type_params(a, subst))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        },
        TypeTerm::Wrapper { kind, inner } => TypeTerm::Wrapper {
            kind: *kind,
            inner: Box::new(substitute_type_params(inner, subst)),
        },
        TypeTerm::Callable { params, ret } => TypeTerm::Callable {
            params: params
                .iter()
                .map(|p| substitute_type_params(p, subst))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            ret: Box::new(substitute_type_params(ret, subst)),
        },
        TypeTerm::Union(elems) => TypeTerm::Union(
            elems
                .iter()
                .map(|e| substitute_type_params(e, subst))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        ),
        TypeTerm::Dynamic => TypeTerm::Dynamic,
    }
}

fn unify_single_level(
    pattern: &TypeTerm,
    actual: &TypeTerm,
    subst: &mut BTreeMap<DeclId, TypeTerm>,
) {
    match (pattern, actual) {
        (TypeTerm::TypeParam(tp), act) => {
            subst.entry(*tp).or_insert_with(|| act.clone());
        }
        (
            TypeTerm::Nominal {
                type_decl: pd,
                args: pargs,
            },
            TypeTerm::Nominal {
                type_decl: ad,
                args: aargs,
            },
        ) if pd == ad => {
            for (pa, aa) in pargs.iter().zip(aargs.iter()) {
                if let TypeTerm::TypeParam(tp) = pa {
                    subst.entry(*tp).or_insert_with(|| aa.clone());
                }
            }
        }
        (
            TypeTerm::Wrapper {
                kind: pk,
                inner: pi,
            },
            TypeTerm::Wrapper {
                kind: ak,
                inner: ai,
            },
        ) if pk == ak => {
            if let TypeTerm::TypeParam(tp) = pi.as_ref() {
                subst.entry(*tp).or_insert_with(|| ai.as_ref().clone());
            }
        }
        (
            TypeTerm::Callable {
                params: pp,
                ret: pr,
            },
            TypeTerm::Callable {
                params: ap,
                ret: ar,
            },
        ) => {
            for (p, a) in pp.iter().zip(ap.iter()) {
                if let TypeTerm::TypeParam(tp) = p {
                    subst.entry(*tp).or_insert_with(|| a.clone());
                }
            }
            if let TypeTerm::TypeParam(tp) = pr.as_ref() {
                subst.entry(*tp).or_insert_with(|| ar.as_ref().clone());
            }
        }
        _ => {}
    }
}

fn unwrap_nominal_args(ty: &TypeTerm) -> Option<&[TypeTerm]> {
    let mut cur = ty;
    while let TypeTerm::Wrapper { inner, .. } = cur {
        cur = inner;
    }
    match cur {
        TypeTerm::Nominal { args, .. } => Some(args),
        _ => None,
    }
}

/// Substitutes receiver type arguments into a generic member within the functor budget.
pub fn subst_member_type(
    member_type: &TypeTerm,
    type_params: &[DeclId],
    recv_type: &TypeTerm,
    budget: &mut FunctorBudget,
) -> TypeTerm {
    if budget.exceeded {
        return TypeTerm::Dynamic;
    }
    let mut subst = BTreeMap::new();
    if let Some(args) = unwrap_nominal_args(recv_type) {
        for (tp, arg) in type_params.iter().zip(args.iter()) {
            subst.insert(*tp, arg.clone());
        }
    }
    let out = substitute_type_params(member_type, &subst).normalize_bounded(MAX_FUNCTOR_TYPE_DEPTH);
    if !budget.record_term(&out) {
        return TypeTerm::Dynamic;
    }
    out
}

/// Resolves a generic call's return type within the functor budget.
pub fn subst_call_return_type(
    callable_type: &TypeTerm,
    type_params: &[DeclId],
    recv_type: Option<&TypeTerm>,
    explicit_type_args: &[TypeTerm],
    call_arg_types: &[TypeTerm],
    budget: &mut FunctorBudget,
) -> TypeTerm {
    if budget.exceeded {
        return TypeTerm::Dynamic;
    }
    let TypeTerm::Callable { params, ret } = callable_type else {
        return TypeTerm::Dynamic;
    };
    let mut subst = BTreeMap::new();
    // Explicit type arguments take precedence.
    if !explicit_type_args.is_empty() {
        for (tp, arg) in type_params.iter().zip(explicit_type_args.iter()) {
            subst.insert(*tp, arg.clone());
        }
    }
    // Fill remaining type parameters from the receiver.
    if let Some(rt) = recv_type
        && let Some(args) = unwrap_nominal_args(rt)
    {
        for (tp, arg) in type_params.iter().zip(args.iter()) {
            subst.entry(*tp).or_insert_with(|| arg.clone());
        }
    }
    // Infer unbound parameters by matching one level of type structure in the call arguments.
    for (p, a) in params.iter().zip(call_arg_types.iter()) {
        unify_single_level(p, a, &mut subst);
    }
    let out = substitute_type_params(ret, &subst).normalize_bounded(MAX_FUNCTOR_TYPE_DEPTH);
    if !budget.record_term(&out) {
        return TypeTerm::Dynamic;
    }
    out
}

/// Tracks narrowed types inherited through lexical scopes and invalidated by reassignment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NarrowingScopeTracker {
    overrides: BTreeMap<(ScopeId, DeclId), TypeTerm>,
    reassigned_in_scope: BTreeSet<(ScopeId, DeclId)>,
}

impl NarrowingScopeTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_reassignment(&mut self, scope: ScopeId, decl: DeclId) {
        self.reassigned_in_scope.insert((scope, decl));
        self.overrides.remove(&(scope, decl));
    }

    pub fn add_narrowing(&mut self, scope: ScopeId, decl: DeclId, narrowed: TypeTerm) {
        if self.reassigned_in_scope.contains(&(scope, decl)) {
            return;
        }
        self.overrides.insert((scope, decl), narrowed);
    }

    pub fn narrowed_type(&self, scope: ScopeId, decl: DeclId) -> Option<&TypeTerm> {
        if self.reassigned_in_scope.contains(&(scope, decl)) {
            return None;
        }
        self.overrides.get(&(scope, decl))
    }

    /// Follows `LEX` edges to a narrowed type unless an intervening assignment invalidates it.
    pub fn narrowed_type_in_graph(
        &self,
        graph: &ScopeGraph,
        start: ScopeId,
        decl: DeclId,
    ) -> Option<&TypeTerm> {
        let mut cur = start;
        let mut visited = BTreeSet::new();
        while visited.insert(cur) {
            if self.reassigned_in_scope.contains(&(cur, decl)) {
                return None;
            }
            if let Some(ty) = self.overrides.get(&(cur, decl)) {
                return Some(ty);
            }
            if let Some(edges) = graph.edges.get(&cur)
                && let Some(&(_, parent)) = edges
                    .iter()
                    .find(|(lbl, _)| matches!(lbl, EdgeLabel::Lex | EdgeLabel::TargetHost))
            {
                cur = parent;
                continue;
            }
            break;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::{DeclMeta, Visibility};
    use lignin_base::{BoundaryId, CanonicalAstId, FileId, LocalNodeIndex};

    #[test]
    fn type_term_reentry_widening_shell_preservation_and_union_flattening() {
        let list_decl = DeclId(1);
        let nested = TypeTerm::Nominal {
            type_decl: list_decl,
            args: Box::new([TypeTerm::Nominal {
                type_decl: list_decl,
                args: Box::new([TypeTerm::TypeParam(DeclId(2))]),
            }]),
        };
        let norm = nested.normalize_bounded(MAX_FUNCTOR_TYPE_DEPTH);
        match norm {
            TypeTerm::Nominal { type_decl, args } => {
                assert_eq!(type_decl, list_decl);
                assert_eq!(args.len(), 1);
                match &args[0] {
                    TypeTerm::Nominal {
                        args: inner_args, ..
                    } => {
                        assert_eq!(inner_args[0], TypeTerm::Dynamic);
                    }
                    other => panic!("expected widened Nominal shell, got {other:?}"),
                }
            }
            other => panic!("expected Nominal, got {other:?}"),
        }

        // The outer nominal type survives truncation at the depth limit.
        let deep = TypeTerm::Nominal {
            type_decl: DeclId(10),
            args: Box::new([TypeTerm::Nominal {
                type_decl: DeclId(11),
                args: Box::new([TypeTerm::Nominal {
                    type_decl: DeclId(12),
                    args: Box::new([TypeTerm::TypeParam(DeclId(13))]),
                }]),
            }]),
        };
        let trunc = deep.normalize_bounded(1);
        match trunc {
            TypeTerm::Nominal { type_decl, args } => {
                assert_eq!(type_decl, DeclId(10));
                assert!(matches!(
                    &args[0],
                    TypeTerm::Nominal { type_decl: DeclId(11), args: a } if a.len() == 1 && a[0] == TypeTerm::Dynamic
                ));
            }
            other => panic!("expected outer Nominal shell preserved, got {other:?}"),
        }

        // Flatten nested unions and remove duplicate members.
        let t1 = TypeTerm::Nominal {
            type_decl: DeclId(1),
            args: Box::new([]),
        };
        let t2 = TypeTerm::Nominal {
            type_decl: DeclId(2),
            args: Box::new([]),
        };
        let t3 = TypeTerm::Nominal {
            type_decl: DeclId(3),
            args: Box::new([]),
        };
        let nested_union = TypeTerm::Union(Box::new([
            t1.clone(),
            TypeTerm::Union(Box::new([t2.clone(), t3.clone(), t1.clone()])),
        ]));
        let flat = nested_union.normalize_bounded(MAX_TYPE_TERM_DEPTH);
        match flat {
            TypeTerm::Union(elems) => assert_eq!(elems.len(), 3),
            other => panic!("expected flattened 3-elem Union, got {other:?}"),
        }

        let interner = TypeInterner::new();
        let id1 = interner.intern(nested.clone());
        let id2 = interner.intern(nested);
        assert_eq!(id1, id2);
        assert_eq!(interner.digest(id1), interner.digest(id2));
    }

    #[test]
    fn narrowing_scope_walks_lex_and_invalidates_on_reassignment() {
        let mut g = ScopeGraph::new();
        let outer = g.new_scope();
        let inner = g.new_scope();
        g.add_edge(inner, EdgeLabel::Lex, outer);

        let mut tracker = NarrowingScopeTracker::new();
        let d = DeclId(5);
        let ty = TypeTerm::Nominal {
            type_decl: DeclId(10),
            args: Box::new([]),
        };
        tracker.add_narrowing(outer, d, ty.clone());
        assert_eq!(tracker.narrowed_type_in_graph(&g, inner, d), Some(&ty));
        tracker.record_reassignment(inner, d);
        assert_eq!(tracker.narrowed_type_in_graph(&g, inner, d), None);
        assert_eq!(tracker.narrowed_type_in_graph(&g, outer, d), Some(&ty));
        tracker.record_reassignment(outer, d);
        assert_eq!(tracker.narrowed_type_in_graph(&g, outer, d), None);
    }

    #[test]
    fn type_as_scope_auto_deref_member_lookup() {
        let mut g = ScopeGraph::new();
        let pkg = g.new_scope();
        let user_scope = g.new_scope();
        let cid = CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(0));

        let user_ty = g.add_decl(
            pkg,
            Namespace::Type,
            SymbolId(1),
            cid,
            DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Type,
                assoc_scope: Some(user_scope),
                type_term: None,
            },
        );
        let save_sym = SymbolId(2);
        let save_method = g.add_decl(
            user_scope,
            Namespace::Value,
            save_sym,
            cid,
            DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Value,
                assoc_scope: None,
                type_term: None,
            },
        );
        let user_var = g.add_decl(
            pkg,
            Namespace::Value,
            SymbolId(3),
            cid,
            DeclMeta {
                visibility: Visibility::Private,
                entity_kind: EntityKind::Value,
                assoc_scope: None,
                type_term: Some(TypeTerm::Wrapper {
                    kind: WrapperKind::Ptr,
                    inner: Box::new(TypeTerm::Nominal {
                        type_decl: user_ty,
                        args: Box::new([]),
                    }),
                }),
            },
        );
        assert_eq!(
            resolve_member_access(
                &g,
                user_var,
                save_sym,
                &ScopeLanguageConfig {
                    auto_deref_wrappers: &[WrapperKind::Ptr],
                    ..ScopeLanguageConfig::DEFAULT
                }
            ),
            Resolution::Exact(save_method)
        );
    }

    #[test]
    fn canonical_digest_and_effective_members_and_functors() {
        let key_fn = |d: DeclId| {
            (
                CanonicalUnitKey::from("pkg.mod"),
                BoundaryId::ROOT,
                LocalNodeIndex(d.0),
            )
        };
        let u1 = TypeTerm::Union(Box::new([
            TypeTerm::Nominal {
                type_decl: DeclId(1),
                args: Box::new([]),
            },
            TypeTerm::Nominal {
                type_decl: DeclId(2),
                args: Box::new([]),
            },
        ]));
        let u2 = TypeTerm::Union(Box::new([
            TypeTerm::Nominal {
                type_decl: DeclId(2),
                args: Box::new([]),
            },
            TypeTerm::Nominal {
                type_decl: DeclId(1),
                args: Box::new([]),
            },
        ]));
        assert_eq!(
            u1.digest128_canonical(&key_fn),
            u2.digest128_canonical(&key_fn)
        );

        let t_param = DeclId(100);
        let box_decl = DeclId(200);
        let int_ty = TypeTerm::Nominal {
            type_decl: DeclId(1),
            args: Box::new([]),
        };
        let recv = TypeTerm::Nominal {
            type_decl: box_decl,
            args: Box::new([int_ty.clone()]),
        };
        let mut budget = FunctorBudget::default();
        assert_eq!(
            subst_member_type(
                &TypeTerm::TypeParam(t_param),
                &[t_param],
                &recv,
                &mut budget
            ),
            int_ty
        );
        let after_first = budget.created;
        assert_eq!(
            subst_member_type(
                &TypeTerm::TypeParam(t_param),
                &[t_param],
                &recv,
                &mut budget
            ),
            int_ty
        );
        assert_eq!(budget.created, after_first);

        let call_ptr = TypeTerm::Callable {
            params: Box::new([TypeTerm::Wrapper {
                kind: WrapperKind::Ptr,
                inner: Box::new(TypeTerm::TypeParam(t_param)),
            }]),
            ret: Box::new(TypeTerm::TypeParam(t_param)),
        };
        let ptr_int = TypeTerm::Wrapper {
            kind: WrapperKind::Ptr,
            inner: Box::new(int_ty.clone()),
        };
        assert_eq!(
            subst_call_return_type(&call_ptr, &[t_param], None, &[], &[ptr_int], &mut budget),
            int_ty
        );

        let str_ty = TypeTerm::Nominal {
            type_decl: DeclId(2),
            args: Box::new([]),
        };
        let recv_str = TypeTerm::Nominal {
            type_decl: box_decl,
            args: Box::new([str_ty]),
        };
        budget.max_terms = budget.created;
        assert_eq!(
            subst_member_type(
                &TypeTerm::TypeParam(t_param),
                &[t_param],
                &recv_str,
                &mut budget
            ),
            TypeTerm::Dynamic
        );
        assert!(budget.exceeded);

        let mut g = ScopeGraph::new();
        let pkg = g.new_scope();
        let base_sc = g.new_scope();
        let derived_sc = g.new_scope();
        g.add_edge(derived_sc, EdgeLabel::Embed, base_sc);
        let cid = CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(0));
        let d_base = g.add_decl(
            base_sc,
            Namespace::Value,
            SymbolId(9),
            cid,
            DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Value,
                assoc_scope: None,
                type_term: None,
            },
        );
        let d_over = g.add_decl(
            derived_sc,
            Namespace::Value,
            SymbolId(9),
            cid,
            DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Value,
                assoc_scope: None,
                type_term: None,
            },
        );
        let derived_ty = g.add_decl(
            pkg,
            Namespace::Type,
            SymbolId(1),
            cid,
            DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Type,
                assoc_scope: Some(derived_sc),
                type_term: None,
            },
        );
        let eff = build_effective_type_members(
            &g,
            &ScopeLanguageConfig {
                auto_deref_wrappers: &[WrapperKind::Ptr],
                ..ScopeLanguageConfig::DEFAULT
            },
        );
        let row = eff
            .iter()
            .find(|r| r.type_decl == derived_ty && r.member_name == SymbolId(9))
            .unwrap();
        assert_eq!(row.target_decl, d_over);
        assert_eq!(row.status, 0);
        assert_ne!(row.target_decl, d_base);
    }
}
