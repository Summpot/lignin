//! Type-as-Scope 统一归约模型、多维封顶 TypeTerm 与 Narrowing Scope（规格 04 §3–4）

use std::collections::{BTreeMap, BTreeSet};

use lignin_base::{DeclId, ScopeId, SymbolId, TypeTermDigest128, TypeTermId};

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
    /// 计算跨线程、跨运行确定性的 128 位规范结构摘要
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

    /// 跨进程/跨线程确定性规范摘要（使用 `(CanonicalUnitKey, BoundaryId, LocalNodeIndex)` 而非瞬态 DeclId）
    pub fn digest128_canonical<F>(&self, decl_key: &F) -> TypeTermDigest128
    where
        F: Fn(DeclId) -> (&'static str, lignin_base::BoundaryId, lignin_base::LocalNodeIndex),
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
        F: Fn(DeclId) -> (&'static str, lignin_base::BoundaryId, lignin_base::LocalNodeIndex),
    {
        match self {
            TypeTerm::Nominal { type_decl, args } => {
                let (unit, bid, local) = decl_key(*type_decl);
                h.update(&[1]);
                h.update(unit.as_bytes());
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
                h.update(unit.as_bytes());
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

    /// 归一化与防发散截断：深度、节点数、Union 基数及构造器重入拓宽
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
            return TypeTerm::Dynamic;
        }
        *nodes_used += 1;
        match self {
            TypeTerm::Nominal { type_decl, args } => {
                // 构造器重入拓宽：保留外层 Nominal 壳，内层实参拓宽为 Dynamic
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
                if elems.len() > MAX_UNION_ARITY {
                    return TypeTerm::Dynamic;
                }
                let mut set = BTreeSet::new();
                for e in elems.iter() {
                    set.insert(e.norm_inner(depth + 1, max_depth, nodes_used, ancestors));
                }
                if set.len() > MAX_UNION_ARITY {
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

/// 单调递增 TypeTerm 驻留表（缓存 TypeTermDigest128）
#[derive(Clone, Debug, Default)]
pub struct TypeInterner {
    by_digest: BTreeMap<TypeTermDigest128, TypeTermId>,
    terms: Vec<(TypeTerm, TypeTermDigest128)>,
}

impl TypeInterner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn intern(&mut self, term: TypeTerm) -> TypeTermId {
        let bounded = term.normalize_bounded(MAX_TYPE_TERM_DEPTH);
        let digest = bounded.digest128();
        if let Some(&id) = self.by_digest.get(&digest) {
            return id;
        }
        let id = TypeTermId(self.terms.len() as u32);
        self.terms.push((bounded, digest));
        self.by_digest.insert(digest, id);
        id
    }

    pub fn term(&self, id: TypeTermId) -> Option<&TypeTerm> {
        self.terms.get(id.0 as usize).map(|(t, _)| t)
    }

    pub fn digest(&self, id: TypeTermId) -> Option<TypeTermDigest128> {
        self.terms.get(id.0 as usize).map(|(_, d)| *d)
    }
}

/// 预裁剪有效成员表行（供 05 Datalog 单调等值 Join）
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EffectiveTypeMember {
    pub type_decl: DeclId,
    pub member_name: SymbolId,
    pub target_decl: DeclId,
    pub status: u8,
}

/// Type-as-Scope 左侧身份三路分派（规格 04 §3.1）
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
            // auto_deref 透明解引用（如 Go *User -> User）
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

/// 词法 Narrowing Scope 感知的成员访问解析（规格 04 §4）
pub fn resolve_member_access_in_scope(
    graph: &ScopeGraph,
    scope: ScopeId,
    lhs_decl: DeclId,
    member_name: SymbolId,
    cfg: &ScopeLanguageConfig,
    narrowing: Option<&NarrowingScopeTracker>,
) -> Resolution {
    if let Some(tracker) = narrowing
        && let Some(ty) = tracker.narrowed_type(scope, lhs_decl)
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

/// 预裁剪有效成员表构建器（完成 INHERIT*/EMBED* 偏序裁决供 Datalog 单调 Join，规格 04 §3.4）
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

/// 单次递归 SCC Functor 预算控制器（规格 04 §3.2 & 05 §2.3）
#[derive(Clone, Debug)]
pub struct FunctorBudget {
    pub created: usize,
    pub max_terms: usize,
    pub exceeded: bool,
}

impl Default for FunctorBudget {
    fn default() -> Self {
        Self {
            created: 0,
            max_terms: MAX_FUNCTOR_NEW_TERMS_PER_SCC_EVAL,
            exceeded: false,
        }
    }
}

impl FunctorBudget {
    pub fn reset(&mut self) {
        self.created = 0;
        self.exceeded = false;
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

/// 跨函数受控泛型成员类型归约 Functor（规格 04 §3.4 & 05 §2.3）
pub fn subst_member_type(
    member_type: &TypeTerm,
    type_params: &[DeclId],
    recv_type: &TypeTerm,
    budget: &mut FunctorBudget,
) -> TypeTerm {
    if !budget.consume() {
        return TypeTerm::Dynamic;
    }
    let mut subst = BTreeMap::new();
    if let Some(args) = unwrap_nominal_args(recv_type) {
        for (tp, arg) in type_params.iter().zip(args.iter()) {
            subst.insert(*tp, arg.clone());
        }
    }
    substitute_type_params(member_type, &subst).normalize_bounded(MAX_FUNCTOR_TYPE_DEPTH)
}

/// 跨函数受控泛型调用返回类型归约 Functor（规格 04 §3.4 & 05 §2.3）
pub fn subst_call_return_type(
    callable_type: &TypeTerm,
    type_params: &[DeclId],
    recv_type: Option<&TypeTerm>,
    explicit_type_args: &[TypeTerm],
    call_arg_types: &[TypeTerm],
    budget: &mut FunctorBudget,
) -> TypeTerm {
    if !budget.consume() {
        return TypeTerm::Dynamic;
    }
    let TypeTerm::Callable { params, ret } = callable_type else {
        return TypeTerm::Dynamic;
    };
    let mut subst = BTreeMap::new();
    // 优先级 1：显式类型实参
    if !explicit_type_args.is_empty() {
        for (tp, arg) in type_params.iter().zip(explicit_type_args.iter()) {
            subst.insert(*tp, arg.clone());
        }
    }
    // 优先级 2：接收者类型实参
    if let Some(rt) = recv_type
        && let Some(args) = unwrap_nominal_args(rt)
    {
        for (tp, arg) in type_params.iter().zip(args.iter()) {
            subst.entry(*tp).or_insert_with(|| arg.clone());
        }
    }
    // 优先级 3：单层实参结构匹配推导
    for (p, a) in params.iter().zip(call_arg_types.iter()) {
        match (p, a) {
            (TypeTerm::TypeParam(tp), actual) => {
                subst.entry(*tp).or_insert_with(|| actual.clone());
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
            _ => {}
        }
    }
    substitute_type_params(ret, &subst).normalize_bounded(MAX_FUNCTOR_TYPE_DEPTH)
}

/// 词法 Narrowing Scope 覆写表（含块内重赋值失效守卫，规格 04 §4）
#[derive(Clone, Debug, Default)]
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
        self.overrides.get(&(scope, decl))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::{DeclMeta, Visibility};
    use lignin_base::{BoundaryId, CanonicalAstId, FileId, LocalNodeIndex};

    #[test]
    fn type_term_reentry_widening_and_digest() {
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
                    TypeTerm::Nominal { args: inner_args, .. } => {
                        assert_eq!(inner_args[0], TypeTerm::Dynamic);
                    }
                    other => panic!("expected widened Nominal shell, got {other:?}"),
                }
            }
            other => panic!("expected Nominal, got {other:?}"),
        }

        let mut interner = TypeInterner::new();
        let id1 = interner.intern(nested.clone());
        let id2 = interner.intern(nested);
        assert_eq!(id1, id2);
        assert_eq!(interner.digest(id1), interner.digest(id2));
    }

    #[test]
    fn narrowing_scope_invalidates_on_reassignment() {
        let mut tracker = NarrowingScopeTracker::new();
        let s = ScopeId(1);
        let d = DeclId(5);
        let ty = TypeTerm::Nominal {
            type_decl: DeclId(10),
            args: Box::new([]),
        };
        tracker.add_narrowing(s, d, ty.clone());
        assert_eq!(tracker.narrowed_type(s, d), Some(&ty));
        tracker.record_reassignment(s, d);
        assert_eq!(tracker.narrowed_type(s, d), None);
        tracker.add_narrowing(s, d, ty);
        assert_eq!(tracker.narrowed_type(s, d), None);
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
            resolve_member_access(&g, user_var, save_sym, &ScopeLanguageConfig::go()),
            Resolution::Exact(save_method)
        );
    }

    #[test]
    fn canonical_digest_and_effective_members_and_functors() {
        let key_fn = |d: DeclId| ("pkg.mod", BoundaryId::ROOT, LocalNodeIndex(d.0));
        let u1 = TypeTerm::Union(Box::new([
            TypeTerm::Nominal { type_decl: DeclId(1), args: Box::new([]) },
            TypeTerm::Nominal { type_decl: DeclId(2), args: Box::new([]) },
        ]));
        let u2 = TypeTerm::Union(Box::new([
            TypeTerm::Nominal { type_decl: DeclId(2), args: Box::new([]) },
            TypeTerm::Nominal { type_decl: DeclId(1), args: Box::new([]) },
        ]));
        assert_eq!(u1.digest128_canonical(&key_fn), u2.digest128_canonical(&key_fn));

        let t_param = DeclId(100);
        let box_decl = DeclId(200);
        let int_ty = TypeTerm::Nominal { type_decl: DeclId(1), args: Box::new([]) };
        let recv = TypeTerm::Nominal { type_decl: box_decl, args: Box::new([int_ty.clone()]) };
        let mut budget = FunctorBudget::default();
        assert_eq!(
            subst_member_type(&TypeTerm::TypeParam(t_param), &[t_param], &recv, &mut budget),
            int_ty
        );
        let call_ty = TypeTerm::Callable {
            params: Box::new([TypeTerm::TypeParam(t_param)]),
            ret: Box::new(TypeTerm::TypeParam(t_param)),
        };
        assert_eq!(
            subst_call_return_type(&call_ty, &[t_param], None, &[], &[int_ty.clone()], &mut budget),
            int_ty
        );

        // Budget exhaustion
        budget.max_terms = budget.created;
        assert_eq!(
            subst_member_type(&TypeTerm::TypeParam(t_param), &[t_param], &recv, &mut budget),
            TypeTerm::Dynamic
        );
        assert!(budget.exceeded);

        // Effective members with direct override over embedded base
        let mut g = ScopeGraph::new();
        let pkg = g.new_scope();
        let base_sc = g.new_scope();
        let derived_sc = g.new_scope();
        g.add_edge(derived_sc, EdgeLabel::Embed, base_sc);
        let cid = CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(0));
        let d_base = g.add_decl(base_sc, Namespace::Value, SymbolId(9), cid, DeclMeta { visibility: Visibility::Public, entity_kind: EntityKind::Value, assoc_scope: None, type_term: None });
        let d_over = g.add_decl(derived_sc, Namespace::Value, SymbolId(9), cid, DeclMeta { visibility: Visibility::Public, entity_kind: EntityKind::Value, assoc_scope: None, type_term: None });
        let derived_ty = g.add_decl(pkg, Namespace::Type, SymbolId(1), cid, DeclMeta { visibility: Visibility::Public, entity_kind: EntityKind::Type, assoc_scope: Some(derived_sc), type_term: None });
        let eff = build_effective_type_members(&g, &ScopeLanguageConfig::go());
        let row = eff.iter().find(|r| r.type_decl == derived_ty && r.member_name == SymbolId(9)).unwrap();
        assert_eq!(row.target_decl, d_over);
        assert_eq!(row.status, 0);
        assert_ne!(row.target_decl, d_base);
    }
}
