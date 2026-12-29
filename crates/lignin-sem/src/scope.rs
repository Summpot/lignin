//! Declarative scope graphs and a Rust implementation of name resolution over labeled paths.

use std::collections::{BTreeMap, BTreeSet};

use lignin_base::{
    BoundaryId, CanonicalAstId, ConcurrentInterner, DeclId, Digest32, FileId, LocalNodeIndex,
    ScopeId, SymbolId,
};
use smallvec::SmallVec;

pub const GO_UNIVERSE_FILE: FileId = FileId(u32::MAX - 1);
pub const PYTHON_BUILTINS_FILE: FileId = FileId(u32::MAX - 2);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(
    feature = "archive",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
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
#[cfg_attr(
    feature = "archive",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub enum Namespace {
    Value,
    Type,
    Package,
    Label,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(
    feature = "archive",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub enum EntityKind {
    Module,
    Type,
    Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(
    feature = "archive",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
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

/// Language-specific rules for legal scope paths and shadowing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeLanguageConfig {
    pub language_name: &'static str,
    pub skip_class_lex_for_nested_fn: bool,
    pub auto_deref_wrappers: Vec<crate::types::WrapperKind>,
    pub allow_labels: Vec<EdgeLabel>,
}

impl ScopeLanguageConfig {
    /// Go lexical lookup can continue through the package to the universe scope.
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

    /// Python lookup accounts for `global`, `nonlocal`, wildcard imports and built-ins. Nested
    /// functions skip the enclosing class body.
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

    /// Lower ranks take precedence. For example, an explicit import shadows a wildcard import at
    /// the same depth.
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

/// Scope tags identify Python class bodies to skip and comprehension targets to resolve through
/// `TARGET_HOST`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(
    feature = "archive",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub enum ScopeTag {
    Module,
    Package,
    Function,
    Class,
    Block,
    Comprehension,
    MemberScope,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(
    feature = "archive",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub enum BuiltinTypeKind {
    Int,
    Float,
    Bool,
    Str,
    Bytes,
    None,
}

/// Interpretation of a Go `IndexOrTypeArgsExpr` such as `f[T]`, `f[*T]` or `f[pkg.T]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GoIndexDisambiguation {
    GenericInstantiation(DeclId),
    IndexExpr(DeclId),
    Ambiguous(Vec<DeclId>),
    DynamicUnknown,
    Unresolved,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScopeGraph {
    pub next_scope_id: u32,
    pub next_decl_id: u32,
    pub edges: BTreeMap<ScopeId, Vec<(EdgeLabel, ScopeId)>>,
    pub scope_tags: BTreeMap<ScopeId, ScopeTag>,
    pub decls: BTreeMap<DeclId, Decl>,
    pub decls_by_scope: BTreeMap<ScopeId, Vec<DeclId>>,
    /// Edge labels for members added to an existing scope distinguish fields, methods, static
    /// members and embedded types.
    pub decl_member_edges: BTreeMap<DeclId, EdgeLabel>,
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

    pub fn new_tagged_scope(&mut self, tag: ScopeTag) -> ScopeId {
        let id = self.new_scope();
        self.scope_tags.insert(id, tag);
        id
    }

    /// Adds a Go receiver method from another file or a Python `self` attribute discovered in
    /// Layer 2b to the type's `assoc_scope`. The edge label identifies the access kind.
    pub fn inject_open_member_decl(
        &mut self,
        type_decl: DeclId,
        label: EdgeLabel,
        name: SymbolId,
        canonical_ast_id: CanonicalAstId,
        meta: DeclMeta,
    ) -> Option<DeclId> {
        let assoc = self.decls.get(&type_decl)?.meta.assoc_scope?;
        let did = self.add_decl(assoc, Namespace::Value, name, canonical_ast_id, meta);
        self.decl_member_edges.insert(did, label);
        Some(did)
    }

    /// Follows `TARGET_HOST` edges out of Python comprehensions to find the binding scope of an
    /// assignment expression (`:=`).
    pub fn resolve_walrus_host(&self, start: ScopeId) -> ScopeId {
        let mut cur = start;
        let mut seen = BTreeSet::new();
        while seen.insert(cur) {
            if let Some(edges) = self.edges.get(&cur)
                && let Some(&(_, host)) =
                    edges.iter().find(|(lbl, _)| *lbl == EdgeLabel::TargetHost)
            {
                cur = host;
                continue;
            }
            break;
        }
        cur
    }

    /// Populates Go's `UNIVERSE` scope with predefined types, constants and functions.
    pub fn populate_go_universe(&mut self, interner: &ConcurrentInterner) -> ScopeId {
        let uni = self.new_tagged_scope(ScopeTag::Package);
        let synthetic_file = GO_UNIVERSE_FILE;
        let mut idx = 0u32;
        let builtin_types = [
            "bool",
            "byte",
            "complex64",
            "complex128",
            "error",
            "float32",
            "float64",
            "int",
            "int8",
            "int16",
            "int32",
            "int64",
            "rune",
            "string",
            "uint",
            "uint8",
            "uint16",
            "uint32",
            "uint64",
            "uintptr",
            "any",
            "comparable",
        ];
        for name in builtin_types {
            let sym = interner.intern(name);
            let cid = CanonicalAstId::new(synthetic_file, BoundaryId::ROOT, LocalNodeIndex(idx));
            idx += 1;
            let member_sc = self.new_tagged_scope(ScopeTag::MemberScope);
            let meta = DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Type,
                assoc_scope: Some(member_sc),
                type_term: None,
            };
            self.add_decl(uni, Namespace::Type, sym, cid, meta.clone());
            self.add_decl(uni, Namespace::Value, sym, cid, meta);
        }
        let builtin_values = [
            "true", "false", "iota", "nil", "append", "cap", "clear", "close", "complex", "copy",
            "delete", "imag", "len", "make", "max", "min", "new", "panic", "print", "println",
            "real", "recover",
        ];
        for name in builtin_values {
            let sym = interner.intern(name);
            let cid = CanonicalAstId::new(synthetic_file, BoundaryId::ROOT, LocalNodeIndex(idx));
            idx += 1;
            self.add_decl(
                uni,
                Namespace::Value,
                sym,
                cid,
                DeclMeta {
                    visibility: Visibility::Public,
                    entity_kind: EntityKind::Value,
                    assoc_scope: None,
                    type_term: None,
                },
            );
        }
        uni
    }

    /// Populates Python's `BUILTIN` scope with core types, methods and functions.
    pub fn populate_python_builtins(&mut self, interner: &ConcurrentInterner) -> ScopeId {
        let bi = self.new_tagged_scope(ScopeTag::Module);
        let synthetic_file = PYTHON_BUILTINS_FILE;
        let mut idx = 0u32;
        let builtin_types: &[(&str, &[&str])] = &[
            (
                "object",
                &["__init__", "__str__", "__repr__", "__eq__", "__hash__"],
            ),
            ("int", &["bit_length", "to_bytes", "from_bytes"]),
            ("float", &["is_integer", "hex"]),
            ("bool", &[]),
            (
                "str",
                &[
                    "strip",
                    "split",
                    "join",
                    "replace",
                    "startswith",
                    "endswith",
                    "lower",
                    "upper",
                    "format",
                    "encode",
                ],
            ),
            (
                "bytes",
                &["decode", "split", "strip", "startswith", "endswith"],
            ),
            (
                "list",
                &[
                    "append", "extend", "pop", "insert", "remove", "clear", "sort", "copy",
                ],
            ),
            (
                "dict",
                &[
                    "get",
                    "keys",
                    "values",
                    "items",
                    "pop",
                    "update",
                    "setdefault",
                    "clear",
                ],
            ),
            (
                "set",
                &["add", "remove", "discard", "union", "intersection", "clear"],
            ),
            ("tuple", &["count", "index"]),
            ("BaseException", &["args", "add_note"]),
            ("Exception", &["args", "add_note"]),
            ("ValueError", &[]),
            ("TypeError", &[]),
            ("KeyError", &[]),
            ("RuntimeError", &[]),
            ("OSError", &[]),
            ("FileNotFoundError", &[]),
        ];
        for (name, methods) in builtin_types {
            let sym = interner.intern(name);
            let cid = CanonicalAstId::new(synthetic_file, BoundaryId::ROOT, LocalNodeIndex(idx));
            idx += 1;
            let assoc = self.new_tagged_scope(ScopeTag::MemberScope);
            for m in *methods {
                let mcid =
                    CanonicalAstId::new(synthetic_file, BoundaryId::ROOT, LocalNodeIndex(idx));
                idx += 1;
                let md = self.add_decl(
                    assoc,
                    Namespace::Value,
                    interner.intern(m),
                    mcid,
                    DeclMeta {
                        visibility: Visibility::Public,
                        entity_kind: EntityKind::Value,
                        assoc_scope: None,
                        type_term: None,
                    },
                );
                self.decl_member_edges.insert(md, EdgeLabel::Method);
            }
            let meta = DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Type,
                assoc_scope: Some(assoc),
                type_term: None,
            };
            self.add_decl(bi, Namespace::Type, sym, cid, meta.clone());
            self.add_decl(bi, Namespace::Value, sym, cid, meta);
        }
        let builtin_fns = [
            "None",
            "True",
            "False",
            "len",
            "print",
            "open",
            "range",
            "enumerate",
            "zip",
            "isinstance",
            "issubclass",
            "getattr",
            "setattr",
            "hasattr",
            "delattr",
            "super",
            "type",
            "id",
            "repr",
            "sorted",
            "reversed",
            "min",
            "max",
            "sum",
            "any",
            "all",
            "iter",
            "next",
            "map",
            "filter",
            "abs",
            "round",
            "chr",
            "ord",
            "hex",
            "bin",
            "oct",
            "hash",
            "callable",
            "dir",
            "vars",
            "locals",
            "globals",
            "input",
        ];
        for name in builtin_fns {
            let sym = interner.intern(name);
            let cid = CanonicalAstId::new(synthetic_file, BoundaryId::ROOT, LocalNodeIndex(idx));
            idx += 1;
            self.add_decl(
                bi,
                Namespace::Value,
                sym,
                cid,
                DeclMeta {
                    visibility: Visibility::Public,
                    entity_kind: EntityKind::Value,
                    assoc_scope: None,
                    type_term: None,
                },
            );
        }
        bi
    }

    /// Combines files in a Go package so they share declarations and receiver methods through a
    /// common `PKG` scope.
    pub fn merge_go_package_files(
        &mut self,
        file_scopes: &[ScopeId],
        universe_scope: Option<ScopeId>,
    ) -> ScopeId {
        let pkg = self.new_tagged_scope(ScopeTag::Package);
        if let Some(uni) = universe_scope {
            self.add_edge(pkg, EdgeLabel::Universe, uni);
        }
        // Copy top-level declarations to the package and add a `PKG` edge from each file.
        for &fs in file_scopes {
            self.add_edge(fs, EdgeLabel::Pkg, pkg);
            let decl_ids: Vec<DeclId> = self.decls_by_scope.get(&fs).cloned().unwrap_or_default();
            for did in decl_ids {
                if let Some(d) = self.decls.get(&did).cloned() {
                    let existing = self.lookup_local(pkg, d.namespace, d.name);
                    if existing.is_empty() {
                        self.decls_by_scope.entry(pkg).or_default().push(did);
                    }
                }
            }
        }
        pkg
    }

    /// Uses `EntityKind` to distinguish indexing from type arguments in Go 1.18 and later.
    pub fn disambiguate_go_index_or_type_args(
        &self,
        scope: ScopeId,
        callee: SymbolId,
        cfg: &ScopeLanguageConfig,
    ) -> GoIndexDisambiguation {
        let type_res = self.resolve_in_scope(scope, Namespace::Type, callee, cfg, None);
        if let Resolution::Exact(did) = type_res {
            return GoIndexDisambiguation::GenericInstantiation(did);
        }
        match self.resolve_in_scope(scope, Namespace::Value, callee, cfg, None) {
            Resolution::Exact(did) => {
                if let Some(d) = self.decls.get(&did) {
                    if d.meta.entity_kind == EntityKind::Type {
                        GoIndexDisambiguation::GenericInstantiation(did)
                    } else {
                        GoIndexDisambiguation::IndexExpr(did)
                    }
                } else {
                    GoIndexDisambiguation::Unresolved
                }
            }
            Resolution::Ambiguous(ds) => GoIndexDisambiguation::Ambiguous(ds),
            Resolution::DynamicUnknown => GoIndexDisambiguation::DynamicUnknown,
            Resolution::Unresolved | Resolution::PluginFault(_) => {
                GoIndexDisambiguation::Unresolved
            }
        }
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

    pub fn lookup_local(
        &self,
        scope: ScopeId,
        namespace: Namespace,
        name: SymbolId,
    ) -> Vec<DeclId> {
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

    /// Resolves a reference with cycle detection and pruning of shadowed paths.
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
        // The selected DFA restricts which sequences of edge labels form valid paths.
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum DfaMode {
            Override,
            Go,
            Python,
            General,
        }
        let dfa_mode = if allowed_override.is_some() {
            DfaMode::Override
        } else {
            match cfg.language_name {
                "go" => DfaMode::Go,
                "python" => DfaMode::Python,
                _ => DfaMode::General,
            }
        };
        let entered_from_fn = self.scope_tags.get(&start) == Some(&ScopeTag::Function);
        let dfa_step = |state: u8, label: EdgeLabel| -> Option<u8> {
            match dfa_mode {
                DfaMode::Override => {
                    if allowed_override.is_some_and(|list| list.contains(&label)) {
                        Some(state)
                    } else {
                        None
                    }
                }
                // Go: LEX* PKG? UNIVERSE? | LEX* IMP EXP
                DfaMode::Go => match (state, label) {
                    (0, EdgeLabel::Lex) => Some(0),
                    (0, EdgeLabel::Pkg) => Some(1),
                    (0, EdgeLabel::Imp) => Some(2),
                    (2, EdgeLabel::Exp) => Some(3),
                    (0 | 1, EdgeLabel::Universe) => Some(3),
                    _ => None,
                },
                // Python function lookup skips `CLASS_LEX`. Comprehensions can follow
                // `TARGET_HOST` to the scope that binds a target.
                DfaMode::Python => match (state, label) {
                    (0, EdgeLabel::Lex | EdgeLabel::TargetHost) => Some(0),
                    (0, EdgeLabel::ClassLex) if !entered_from_fn => Some(0),
                    (0, EdgeLabel::GlobalJmp | EdgeLabel::NonlocalJmp) => Some(1),
                    (0, EdgeLabel::Imp) => Some(4),
                    (4, EdgeLabel::Exp) => Some(1),
                    (1, EdgeLabel::Lex | EdgeLabel::TargetHost) => Some(1),
                    (0 | 1, EdgeLabel::StarImp) => Some(2),
                    (2, EdgeLabel::Exp) => Some(2),
                    (0 | 1 | 2, EdgeLabel::Builtin) => Some(3),
                    _ => None,
                },
                DfaMode::General => {
                    if cfg.allow_labels.contains(&label) {
                        Some(
                            if matches!(label, EdgeLabel::Universe | EdgeLabel::Builtin) {
                                3
                            } else {
                                state
                            },
                        )
                    } else {
                        None
                    }
                }
            }
        };

        // Rank paths by their weakest edge, breaking ties in favor of shorter paths. Equally
        // ranked paths of the same depth remain candidates. Distinct declarations reached through
        // such paths make the reference ambiguous.
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        struct PathOrder {
            rank: u8,
            depth: u32,
        }
        // Shadow only on a better rank or, at equal rank, a shallower depth.
        let strictly_shadows = |a: PathOrder, b: PathOrder| -> bool {
            a.rank < b.rank || (a.rank == b.rank && a.depth < b.depth)
        };

        // Keep the shortest depth per state, allowing all paths tied at that depth.
        let mut best_visited: BTreeMap<(ScopeId, u8, u8), u32> = BTreeMap::new();
        let mut frontier: Vec<(PathOrder, DeclId)> = Vec::new();

        // Queue entries track scope, DFA state, maximum rank, depth and terminal status.
        let mut queue = std::collections::VecDeque::new();
        queue.push_back((start, 0u8, 0u8, 0u32, false));

        while let Some((scope, dfa_state, path_rank, depth, seen_terminal)) = queue.pop_front() {
            let key = (scope, dfa_state, path_rank);
            if let Some(&prev_d) = best_visited.get(&key)
                && depth > prev_d
            {
                continue;
            }
            best_visited.insert(key, depth);

            let cur_order = PathOrder {
                rank: path_rank,
                depth,
            };
            // Prune a path as soon as a candidate on the frontier shadows it.
            if frontier
                .iter()
                .any(|(fo, _)| strictly_shadows(*fo, cur_order))
            {
                continue;
            }

            // A Go import must traverse `IMP` and `EXP` before lookup can reach exported
            // declarations.
            let in_imp_transit = matches!(dfa_mode, DfaMode::Go | DfaMode::Python)
                && dfa_state == 2
                && dfa_mode == DfaMode::Go;

            // A nested Python function skips the enclosing class namespace.
            let skip_class_body = cfg.skip_class_lex_for_nested_fn
                && entered_from_fn
                && scope != start
                && self.scope_tags.get(&scope) == Some(&ScopeTag::Class);

            if !skip_class_body && !in_imp_transit {
                let mut locals = self.lookup_local(scope, namespace, name);
                // Limit open members to the edge labels permitted by this lookup.
                if let Some(allowed) = allowed_override {
                    locals.retain(|did| {
                        self.decl_member_edges
                            .get(did)
                            .is_none_or(|lbl| allowed.contains(lbl))
                    });
                }
                if !locals.is_empty() {
                    // Keep tied candidates so ambiguity remains visible.
                    frontier.retain(|(fo, _)| !strictly_shadows(cur_order, *fo));
                    for d in locals {
                        if !frontier.iter().any(|(_, fd)| *fd == d) {
                            frontier.push((cur_order, d));
                        }
                    }
                    continue;
                }
            }

            if seen_terminal {
                continue;
            }

            if let Some(edges) = self.edges.get(&scope) {
                for &(label, target) in edges {
                    let Some(next_dfa) = dfa_step(dfa_state, label) else {
                        continue;
                    };
                    let next_rank = path_rank.max(cfg.shadow_rank(label));
                    let is_terminal = matches!(label, EdgeLabel::Universe | EdgeLabel::Builtin);
                    queue.push_back((target, next_dfa, next_rank, depth + 1, is_terminal));
                }
            }
        }

        let mut best_decls: Vec<DeclId> = frontier.into_iter().map(|(_, d)| d).collect();
        best_decls.sort();
        best_decls.dedup();
        match best_decls.len() {
            0 => Resolution::Unresolved,
            1 => Resolution::Exact(best_decls[0]),
            _ => Resolution::Ambiguous(best_decls),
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

/// Top-level module interface graph with `stub_entry_scopes` anchors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleInterfaceGraph {
    pub root_scope: ScopeId,
    pub export_scope: ScopeId,
    pub function_owners: BTreeMap<ScopeId, DeclId>,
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
            function_owners: BTreeMap::new(),
            graph: g,
            stub_entry_scopes: BTreeMap::new(),
            interface_digest,
        }
    }
}

/// Unresolved local contributions to the Layer 2a interface. Only blocks that write `self`
/// attributes contribute.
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
    BuiltinLiteral(BuiltinTypeKind),
    Dynamic,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RawModuleInterface {
    pub exports: Vec<(SymbolId, Namespace, EntityKind, CanonicalAstId)>,
    pub imports: Vec<(SymbolId, u8)>,
    pub stub_boundaries: Vec<BoundaryId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalWrite {
    pub scope: ScopeId,
    pub name: SymbolId,
    pub annotation: Option<String>,
    pub rhs: String,
    pub context_manager: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BodyScopeGraph {
    pub boundary_id: BoundaryId,
    pub entry_port: ScopeId,
    pub graph: ScopeGraph,
    pub members: BTreeMap<CanonicalAstId, (CanonicalAstId, SymbolId)>,
    /// Literal sites and the builtin names supplied by the grammar.
    pub literal_types: BTreeMap<LocalNodeIndex, SymbolId>,
    /// A named jump affects only the specified symbol in this function.
    pub name_jumps: BTreeMap<SymbolId, EdgeLabel>,
    pub star_imports: Vec<lignin_syntax::RawImportSpec>,
    pub external_scopes: BTreeMap<u32, ScopeId>,
    pub narrowings: BTreeMap<ScopeId, (SymbolId, String)>,
    pub writes: BTreeMap<LocalNodeIndex, LocalWrite>,
    pub calls: BTreeMap<CanonicalAstId, CanonicalAstId>,
    /// Import declaration, source module, and original name for a named import.
    pub imported_names: BTreeMap<CanonicalAstId, (lignin_syntax::RawImportSpec, Option<SymbolId>)>,
    pub stub_entry_scopes: BTreeMap<BoundaryId, ScopeId>,
    pub has_self_attr_write: bool,
    pub local_imports: Box<[lignin_syntax::RawImportSpec]>,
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
        assert_eq!(
            g.resolve_ref(&r_inner, &ScopeLanguageConfig::go()),
            Resolution::Exact(d_inner)
        );

        // Missing symbol terminates cleanly despite cycle
        let r_missing = Ref {
            scope: inner,
            namespace: Namespace::Value,
            name: SymbolId(99),
            canonical_ast_id: ast_id(4),
        };
        assert_eq!(
            g.resolve_ref(&r_missing, &ScopeLanguageConfig::go()),
            Resolution::Unresolved
        );

        // From outer resolves to outer decl
        let r_outer = Ref {
            scope: outer,
            namespace: Namespace::Value,
            name: x,
            canonical_ast_id: ast_id(5),
        };
        assert_eq!(
            g.resolve_ref(&r_outer, &ScopeLanguageConfig::python()),
            Resolution::Exact(d_outer)
        );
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

    #[test]
    fn dfa_rejects_invalid_pkg_then_lex_and_detects_ambiguous_star_import() {
        let mut g = ScopeGraph::new();
        let file_s = g.new_scope();
        let pkg_s = g.new_scope();
        let bad_lex = g.new_scope();
        g.add_edge(file_s, EdgeLabel::Pkg, pkg_s);
        g.add_edge(pkg_s, EdgeLabel::Lex, bad_lex); // invalid in Go DFA: PKG -> LEX
        let target_sym = SymbolId(50);
        g.add_decl(
            bad_lex,
            Namespace::Value,
            target_sym,
            ast_id(10),
            DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Value,
                assoc_scope: None,
                type_term: None,
            },
        );
        assert_eq!(
            g.resolve_in_scope(
                file_s,
                Namespace::Value,
                target_sym,
                &ScopeLanguageConfig::go(),
                None
            ),
            Resolution::Unresolved
        );

        // Equal-rank dual STAR_IMP in Python -> Ambiguous
        let mut pg = ScopeGraph::new();
        let mod_s = pg.new_tagged_scope(ScopeTag::Module);
        let s1 = pg.new_tagged_scope(ScopeTag::Module);
        let s2 = pg.new_tagged_scope(ScopeTag::Module);
        pg.add_edge(mod_s, EdgeLabel::StarImp, s1);
        pg.add_edge(mod_s, EdgeLabel::StarImp, s2);
        let sym = SymbolId(77);
        let d1 = pg.add_decl(
            s1,
            Namespace::Value,
            sym,
            ast_id(1),
            DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Value,
                assoc_scope: None,
                type_term: None,
            },
        );
        let d2 = pg.add_decl(
            s2,
            Namespace::Value,
            sym,
            ast_id(2),
            DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Value,
                assoc_scope: None,
                type_term: None,
            },
        );
        assert_eq!(
            pg.resolve_in_scope(
                mod_s,
                Namespace::Value,
                sym,
                &ScopeLanguageConfig::python(),
                None
            ),
            Resolution::Ambiguous(vec![d1, d2])
        );
    }

    #[test]
    fn open_member_injection_mounts_receiver_method() {
        let mut g = ScopeGraph::new();
        let pkg = g.new_tagged_scope(ScopeTag::Package);
        let user_scope = g.new_tagged_scope(ScopeTag::MemberScope);
        let user_ty = g.add_decl(
            pkg,
            Namespace::Type,
            SymbolId(1),
            ast_id(1),
            DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Type,
                assoc_scope: Some(user_scope),
                type_term: None,
            },
        );
        let save = SymbolId(2);
        let m = g.inject_open_member_decl(
            user_ty,
            EdgeLabel::Method,
            save,
            ast_id(2),
            DeclMeta {
                visibility: Visibility::Public,
                entity_kind: EntityKind::Value,
                assoc_scope: None,
                type_term: None,
            },
        );
        assert!(m.is_some());
        assert_eq!(
            g.lookup_local(user_scope, Namespace::Value, save),
            vec![m.unwrap()]
        );
    }
}
