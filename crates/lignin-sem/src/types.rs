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
            graph.resolve_in_scope(
                assoc,
                Namespace::Value,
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
}
