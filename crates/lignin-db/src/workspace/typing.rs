//! Resolve signature and body type evidence against canonical declarations.
//! Type ids belong to the workspace interner. Fact rows retain AST identities.
use super::*;
use lignin_base::{DeclId, LocalNodeIndex, SymbolId, TypeTermId};
use lignin_ql::{SessionAgnosticRow as Row, SessionAgnosticValue as V, pred_key};
use lignin_sem::{FunctorBudget, TypeInterner, TypeTerm as Ty, WrapperKind};
use smallvec::smallvec;
type Ast = CanonicalAstId;

#[derive(Default)]
pub(super) struct TypeIndex {
    names: BTreeMap<FileId, BTreeMap<String, DeclId>>,
    declarations: BTreeMap<DeclId, Ast>,
    params: BTreeMap<DeclId, Vec<DeclId>>,
    generic_functions: BTreeSet<Ast>,
    type_members: BTreeSet<Ast>,
    functions: BTreeMap<FileId, BTreeMap<String, (Ast, Ty)>>,
    sites: BTreeMap<(FileId, BoundaryId), BTreeMap<SymbolId, (DeclId, Ty)>>,
    members: BTreeMap<DeclId, BTreeMap<SymbolId, Vec<(Ast, Ty)>>>,
    pub member_types: BTreeMap<Ast, (Ty, Vec<DeclId>)>,
    pub callable_params: BTreeMap<TypeTermId, Vec<DeclId>>,
    roots: BTreeMap<FileId, BTreeMap<Ast, Ty>>,
}
fn declaration(file: FileId, local: u32) -> Ast {
    Ast::new(file, BoundaryId::ROOT, LocalNodeIndex(local))
}
fn split_args(s: &str) -> Vec<&str> {
    split_outer(s, ',')
}
fn split_outer(s: &str, separator: char) -> Vec<&str> {
    if s.trim().is_empty() {
        return Vec::new();
    }
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match c {
            '[' | '(' | '{' => depth += 1,
            ']' | ')' | '}' => depth = depth.saturating_sub(1),
            c if c == separator && depth == 0 => {
                args.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < s.len() {
        args.push(s[start..].trim());
    }
    args
}
fn base(t: &Ty) -> Option<DeclId> {
    match t {
        Ty::Nominal { type_decl, .. } => Some(*type_decl),
        Ty::Wrapper { inner, .. } => base(inner),
        _ => None,
    }
}
impl TypeIndex {
    fn parse(
        &self,
        file: FileId,
        text: &str,
        variables: &BTreeMap<String, DeclId>,
        depth: u8,
    ) -> Ty {
        if depth >= lignin_sem::MAX_TYPE_TERM_DEPTH {
            return Ty::Dynamic;
        }
        let text = text.trim().trim_matches(['\'', '"']);
        if text.contains('|') {
            let alternatives = split_outer(text, '|');
            if alternatives.len() > 1 {
                if alternatives.len() == 2 && alternatives.contains(&"None") {
                    let other = alternatives.iter().find(|&&s| s != "None").unwrap_or(&"");
                    return Ty::Wrapper {
                        kind: WrapperKind::Optional,
                        inner: Box::new(self.parse(file, other, variables, depth + 1)),
                    };
                }
                return Ty::Union(
                    alternatives
                        .into_iter()
                        .map(|s| self.parse(file, s, variables, depth + 1))
                        .collect(),
                );
            }
        }
        if let Some(inner) = text.strip_prefix('*') {
            return Ty::Wrapper {
                kind: WrapperKind::Ptr,
                inner: Box::new(self.parse(file, inner, variables, depth + 1)),
            };
        }
        if let Some(&v) = variables.get(text) {
            return Ty::TypeParam(v);
        }
        let (name, args) = text.split_once('[').map_or((text, ""), |(name, rest)| {
            (name, rest.trim_end().strip_suffix(']').unwrap_or(""))
        });
        if matches!(name.trim(), "Optional" | "typing.Optional") {
            return Ty::Wrapper {
                kind: WrapperKind::Optional,
                inner: Box::new(self.parse(file, args, variables, depth + 1)),
            };
        }
        if matches!(name.trim(), "Union" | "typing.Union") {
            return Ty::Union(
                split_args(args)
                    .iter()
                    .map(|arg| self.parse(file, arg, variables, depth + 1))
                    .collect(),
            );
        }
        let Some(&type_decl) = self.names.get(&file).and_then(|ns| ns.get(name.trim())) else {
            return Ty::Dynamic;
        };
        let args = split_args(args)
            .into_iter()
            .map(|arg| self.parse(file, arg, variables, depth + 1))
            .collect();
        Ty::Nominal { type_decl, args }
    }
    fn ty(&self, file: FileId, text: &str) -> Ty {
        self.parse(file, text, &BTreeMap::new(), 0)
    }
    fn instantiate(&self, file: FileId, name: &str, raw: &str) -> Option<(Ast, Ty, Vec<Ty>)> {
        let terms = split_args(raw);
        if terms.is_empty() {
            return None;
        }
        if let Some((target, ty)) = self.functions.get(&file).and_then(|ns| ns.get(name)) {
            if !self.generic_functions.contains(target) {
                return None;
            }
            return Some((
                *target,
                ty.clone(),
                terms.into_iter().map(|arg| self.ty(file, arg)).collect(),
            ));
        }
        let owner = *self.names.get(&file)?.get(name)?;
        if self
            .params
            .get(&owner)
            .is_none_or(|params| params.len() != terms.len())
        {
            return None;
        }
        let args = terms.into_iter().map(|arg| self.ty(file, arg)).collect();
        Some((
            *self.declarations.get(&owner)?,
            Ty::Nominal {
                type_decl: owner,
                args,
            },
            Vec::new(),
        ))
    }
    fn context_value(&self, manager: &Ty, enter: SymbolId) -> Ty {
        let Some(owner) = base(manager) else {
            return Ty::Dynamic;
        };
        let Some([(_, method)]) = self
            .members
            .get(&owner)
            .and_then(|m| m.get(&enter))
            .map(Vec::as_slice)
        else {
            return Ty::Dynamic;
        };
        let params = self.params.get(&owner).map_or(&[][..], Vec::as_slice);
        match lignin_sem::subst_member_type(method, params, manager, &mut FunctorBudget::default())
        {
            Ty::Callable { ret, .. } => *ret,
            _ => Ty::Dynamic,
        }
    }
    fn member(&mut self, owner: DeclId, name: SymbolId, site: Ast, ty: Ty) {
        let members = self
            .members
            .entry(owner)
            .or_default()
            .entry(name)
            .or_default();
        if members.iter().all(|(m, _)| *m != site) {
            members.push((site, ty.clone()));
        }
        self.member_types.insert(
            site,
            (ty, self.params.get(&owner).cloned().unwrap_or_default()),
        );
    }

    pub fn build(snap: &WorkspaceSnapshot, interfaces: &interfaces::Interfaces) -> Self {
        let mut index = Self::default();
        let db = &snap.db;
        let types = &db.shared().types;
        let strings = &db.shared().interner;
        let peers = |file| -> &[FileId] {
            interfaces
                .files
                .get(&file)
                .and_then(|u| snap.layout()?.units.get(u))
                .map_or(&[], |u| u.files.as_ref())
        };
        let key = |file: FileId, local: u32, suffix: &str| {
            let unit = interfaces
                .files
                .get(&file)
                .and_then(|u| snap.layout()?.units.get(u))
                .map(|u| u.canonical_name.0.as_ref())
                .unwrap_or("");
            let path = snap.vfs.entry(file).map_or("", |e| e.path.as_str());
            types.declaration((
                lignin_base::CanonicalUnitKey::new(format!("{unit}\0{path}\0{suffix}")),
                BoundaryId::ROOT,
                LocalNodeIndex(local),
            ))
        };
        let mut variables = BTreeMap::<DeclId, BTreeMap<String, DeclId>>::new();
        for (&file, sk) in snap.file_skeleton_inputs.iter() {
            for row in sk.signatures(db).iter().filter(|s| s.is_type) {
                let id = key(file, row.local, "");
                index
                    .names
                    .entry(file)
                    .or_default()
                    .insert(row.name.clone(), id);
                for &peer in peers(file) {
                    index
                        .names
                        .entry(peer)
                        .or_default()
                        .insert(row.name.clone(), id);
                }
                index.declarations.insert(id, declaration(file, row.local));
                for (p, local) in &row.type_params {
                    let var = key(file, *local, p);
                    variables.entry(id).or_default().insert(p.clone(), var);
                    index.params.entry(id).or_default().push(var);
                }
            }
        }
        let mut functions = Vec::new();
        if let Some(layout) = snap.layout() {
            for (&file, sk) in snap.file_skeleton_inputs.iter() {
                let Some(&origin_unit) = interfaces.files.get(&file) else {
                    continue;
                };
                for row in sk.signatures(db).iter() {
                    let Some(import) = &row.import else { continue };
                    let edge = layout.resolve_import(&crate::ImportRequest {
                        origin_unit,
                        origin_file: file,
                        specifier: import.module.clone(),
                        specifier_sym: strings.intern(&import.module),
                        relative_level: import.relative_level,
                        kind: crate::ImportKind::Module,
                    });
                    let Some(unit) =
                        interfaces::imported_unit(&edge).and_then(|u| layout.units.get(&u))
                    else {
                        continue;
                    };
                    for &target in unit.files.iter() {
                        let Some(sig) = snap.file_skeleton_input(target) else {
                            continue;
                        };
                        for item in sig.signatures(db).iter() {
                            if item.import.is_some()
                                || !item.owner.is_empty()
                                || item.name.is_empty()
                                || import.item.as_ref().is_some_and(|s| s != &item.name)
                            {
                                continue;
                            }
                            if unit.language == LanguageId::GO
                                && !item.name.starts_with(char::is_uppercase)
                            {
                                continue;
                            }
                            let name = if import.item.is_some() {
                                row.name.clone()
                            } else if row.name.is_empty() {
                                item.name.clone()
                            } else {
                                format!("{}.{}", row.name, item.name)
                            };
                            if item.is_type {
                                if let Some(&id) =
                                    index.names.get(&target).and_then(|m| m.get(&item.name))
                                {
                                    index
                                        .names
                                        .entry(file)
                                        .or_default()
                                        .entry(name)
                                        .or_insert(id);
                                }
                            } else {
                                functions.push((file, name, target, item.name.clone()));
                            }
                        }
                    }
                }
            }
        }
        let mut ancestors = BTreeMap::new();
        for (&file, sk) in snap.file_skeleton_inputs.iter() {
            for row in sk.signatures(db).iter() {
                if row.import.is_some() {
                    continue;
                }
                let original = declaration(file, row.local);
                let site = interfaces
                    .anchors
                    .get(&original)
                    .copied()
                    .unwrap_or(original);
                if row.is_type {
                    let Some(owner) = index
                        .names
                        .get(&file)
                        .and_then(|n| n.get(&row.name))
                        .copied()
                    else {
                        continue;
                    };
                    let vars = variables.get(&owner).cloned().unwrap_or_default();
                    let bases: Vec<_> = row
                        .bases
                        .iter()
                        .filter_map(|s| base(&index.parse(file, s, &vars, 0)))
                        .collect();
                    if !bases.is_empty() {
                        ancestors.insert(owner, bases);
                    }
                    index.type_members.extend(
                        row.static_fields
                            .iter()
                            .map(|&local| declaration(file, local)),
                    );
                    for (field, annotation, local) in &row.fields {
                        let ty = index.parse(file, annotation, &vars, 0);
                        index.member(owner, strings.intern(field), declaration(file, *local), ty);
                    }
                    continue;
                }
                let owner = index
                    .names
                    .get(&file)
                    .and_then(|n| n.get(&row.owner))
                    .copied();
                let mut vars = owner
                    .and_then(|id| variables.get(&id))
                    .cloned()
                    .unwrap_or_default();
                let mut type_params = Vec::new();
                for (param, local) in &row.type_params {
                    let var = key(file, *local, param);
                    type_params.push(var);
                    vars.insert(param.clone(), var);
                }
                let mut params = Vec::new();
                for (i, (name, annotation, local)) in row.parameters.iter().enumerate() {
                    let ty = index.parse(file, annotation, &vars, 0);
                    if !matches!(ty, Ty::Dynamic) {
                        index
                            .roots
                            .entry(file)
                            .or_default()
                            .insert(declaration(file, *local), ty.clone());
                    }
                    if i != 0 || owner.is_none() || row.is_static {
                        params.push(ty.clone());
                    }
                    if let Some(body) = row.body {
                        index
                            .sites
                            .entry((file, BoundaryId(body)))
                            .or_default()
                            .insert(strings.intern(name), (key(file, *local, ""), ty));
                    }
                }
                let ret = if let Some(type_decl) = owner
                    && matches!(row.result.trim_matches(['\'', '"']), "Self" | "typing.Self")
                {
                    Ty::Nominal {
                        type_decl,
                        args: Box::new([]),
                    }
                } else {
                    index.parse(file, &row.result, &vars, 0)
                };
                let callable = if row.is_property {
                    ret
                } else {
                    Ty::Callable {
                        params: params.into_boxed_slice(),
                        ret: Box::new(ret),
                    }
                };
                if !type_params.is_empty() {
                    index.generic_functions.insert(site);
                    index
                        .callable_params
                        .insert(types.intern(callable.clone()), type_params);
                }
                if !row.result.is_empty() || owner.is_some() {
                    index
                        .roots
                        .entry(file)
                        .or_default()
                        .insert(site, callable.clone());
                }
                if let Some(owner) = owner {
                    if !row.is_property {
                        index.type_members.insert(site);
                    }
                    index.member(owner, strings.intern(&row.name), site, callable);
                    if let Some(bid) = row.body.map(BoundaryId)
                        && let Some(input) = snap.boundary_block_input(file, bid)
                        && let Some(summary) =
                            crate::portable::summary(input.contributions(db), file, bid, strings)
                    {
                        use lignin_sem::UnresolvedTypeHint as Hint;
                        for c in summary.contributions.iter() {
                            let ty = match &c.rhs_hint {
                                Hint::ParamRef(p) => row
                                    .parameters
                                    .get(*p as usize)
                                    .map(|p| index.parse(file, &p.1, &vars, 0))
                                    .unwrap_or(Ty::Dynamic),
                                Hint::ExplicitAnnotation(s) => index.parse(file, s, &vars, 0),
                                Hint::UnresolvedCtorPath(parts) => index.parse(
                                    file,
                                    &parts
                                        .iter()
                                        .map(|&s| strings.resolve(s).to_string())
                                        .collect::<Vec<_>>()
                                        .join("."),
                                    &vars,
                                    0,
                                ),
                                _ => Ty::Dynamic,
                            };
                            index.member(owner, c.attr_name, c.site, ty);
                        }
                    }
                } else if row.owner.is_empty() {
                    index
                        .functions
                        .entry(file)
                        .or_default()
                        .insert(row.name.clone(), (site, callable.clone()));
                    for &peer in peers(file) {
                        index
                            .functions
                            .entry(peer)
                            .or_default()
                            .insert(row.name.clone(), (site, callable.clone()));
                    }
                }
            }
        }
        for (file, alias, target, name) in functions {
            if let Some(entry) = index
                .functions
                .get(&target)
                .and_then(|ns| ns.get(&name))
                .cloned()
            {
                index
                    .functions
                    .entry(file)
                    .or_default()
                    .entry(alias)
                    .or_insert(entry);
            }
        }
        // A direct declaration shadows inherited candidates. At equal distance
        // keep distinct targets, including both arms of a real ambiguity.
        let mut inherited = BTreeMap::new();
        for &owner in ancestors.keys() {
            let mut queue = VecDeque::from([(owner, 0)]);
            let mut seen = BTreeSet::new();
            let mut depths = BTreeMap::new();
            let mut table = BTreeMap::<SymbolId, Vec<(Ast, Ty)>>::new();
            while let Some((parent, depth)) = queue.pop_front() {
                if !seen.insert(parent) {
                    continue;
                }
                for (&name, rows) in index.members.get(&parent).into_iter().flatten() {
                    if *depths.entry(name).or_insert(depth) != depth {
                        continue;
                    }
                    let candidates = table.entry(name).or_default();
                    for row in rows {
                        if !candidates.contains(row) {
                            candidates.push(row.clone());
                        }
                    }
                }
                if let Some(bases) = ancestors.get(&parent) {
                    queue.extend(bases.iter().map(|&base| (base, depth + 1)));
                }
            }
            inherited.insert(owner, table);
        }
        index.members.extend(inherited);
        index
    }
}

pub(super) fn requires_types(key: CanonicalPredicateKey) -> bool {
    static KEYS: std::sync::LazyLock<BTreeSet<CanonicalPredicateKey>> =
        std::sync::LazyLock::new(|| {
            [
                ("plugin_fault", 2),
                ("resolved_member_access", 3),
                ("unresolved_member_access", 3),
                ("local_type_of", 2),
                ("type_nominal", 2),
                ("effective_type_member", 4),
                ("type_arg", 3),
                ("type_wrapper", 3),
                ("type_union_member", 2),
                ("call_target", 2),
                ("resolves_to", 2),
                ("call_explicit_type", 3),
                ("call_inferred_type", 3),
            ]
            .map(|(n, a)| pred_key(n, a))
            .into()
        });
    KEYS.contains(&key)
}
#[derive(Default)]
pub(super) struct Evidence {
    pub bindings: BTreeMap<Ast, Ast>,
    pub handled: BTreeSet<Ast>,
    rows: BTreeMap<CanonicalPredicateKey, Vec<Row>>,
    described: BTreeSet<TypeTermId>,
}
impl Evidence {
    fn push(&mut self, name: &str, row: Row) {
        self.rows
            .entry(pred_key(name, row.0.len() as u16))
            .or_default()
            .push(row);
    }
    fn describe(&mut self, idx: &TypeIndex, types: &TypeInterner, ty: &Ty) -> TypeTermId {
        let tid = types.intern(ty.clone());
        if !self.described.insert(tid) {
            return tid;
        }
        if let Some(owner) = base(ty).and_then(|d| idx.declarations.get(&d)) {
            self.push(
                "type_nominal",
                Row(smallvec![V::Type(tid), V::CanonicalAst(*owner)]),
            );
        }
        match ty {
            Ty::Nominal { args, .. } => {
                for (i, arg) in args.iter().enumerate() {
                    let inner = self.describe(idx, types, arg);
                    self.push(
                        "type_arg",
                        Row(smallvec![V::Type(tid), V::Int(i as i64), V::Type(inner)]),
                    );
                }
            }
            Ty::Wrapper { kind, inner } => {
                let child = self.describe(idx, types, inner);
                self.push(
                    "type_wrapper",
                    Row(smallvec![
                        V::Type(tid),
                        V::Str(format!("{kind:?}").into()),
                        V::Type(child)
                    ]),
                );
            }
            Ty::Union(elems) => {
                for elem in elems.iter() {
                    let child = self.describe(idx, types, elem);
                    self.push(
                        "type_union_member",
                        Row(smallvec![V::Type(tid), V::Type(child)]),
                    );
                }
            }
            Ty::Callable { params, ret } => {
                for arg in params.iter() {
                    self.describe(idx, types, arg);
                }
                self.describe(idx, types, ret);
            }
            _ => {}
        }
        tid
    }
    pub fn augment(
        &self,
        mut slice: Arc<SessionAgnosticFactSlice>,
    ) -> Arc<SessionAgnosticFactSlice> {
        if slice.predicate == pred_key("unresolved_member_access", 3) && !self.handled.is_empty() {
            let rows=slice.rows.iter().filter(|row|!matches!(row.first(),Some(V::CanonicalAst(id)) if self.handled.contains(id)))
                .map(|r|Row(r.iter().cloned().collect())).collect::<Vec<_>>();
            Arc::make_mut(&mut slice).rows = rows.into();
        }
        if let Some(extra) = self.rows.get(&slice.predicate) {
            let mut rows = extra.clone();
            rows.extend(slice.rows.iter().map(|r| Row(r.iter().cloned().collect())));
            rows.sort_unstable();
            rows.dedup();
            Arc::make_mut(&mut slice).rows = rows.into();
        }
        slice
    }
}

fn write_source(
    tree: &crate::signature::Tree<'_>,
    node: lignin_base::NodeId,
    context_manager: bool,
) -> Option<lignin_base::NodeId> {
    let mut source = if context_manager {
        tree.children(node).next()?
    } else {
        tree.children(node).next_back()?
    };
    while matches!(
        tree.kind(source),
        "" | "ExprList"
            | "Expr"
            | "ParenExpr"
            | "ParenInner"
            | "NormalExpr"
            | "SimpleOrAssignStmtTail"
            | "SimpleOrExprTail"
    ) {
        let mut children = tree.children(source);
        let child = children.next()?;
        if children.next().is_some() {
            return None;
        }
        source = child;
    }
    Some(source)
}

fn argument_sites(
    tree: &crate::signature::Tree<'_>,
    node: lignin_base::NodeId,
    call: Ast,
) -> Vec<Option<Ast>> {
    let Some(mut list) = tree.child(node, "op") else {
        return Vec::new();
    };
    while !tree.arena.nodes[list.0 as usize].is_list() {
        let Some(child) = tree.children(list).next() else {
            return Vec::new();
        };
        list = child;
    }
    tree.children(list)
        .map(|mut arg| {
            while matches!(
                tree.kind(arg),
                "ArgItem" | "CallArg" | "TypeOrExpr" | "NormalExpr" | "Expr" | ""
            ) {
                let Some(child) = (if tree.kind(arg) == "ArgItem" {
                    tree.children(arg).next_back()
                } else {
                    tree.children(arg).next()
                }) else {
                    break;
                };
                arg = child;
            }
            tree.ids
                .local_of(arg)
                .map(|local| Ast::new(call.file, call.boundary, local))
        })
        .collect()
}

struct MemberLookup<'a> {
    type_receivers: BTreeMap<Ast, DeclId>,
    index: &'a TypeIndex,
    db: &'a crate::db::LigninDatabase,
    view: lignin_sem::LocalSemanticView<'a>,
    context: lignin_sem::TypeReductionContext<'a>,
    resolutions: Option<Arc<lignin_sem::ResolvedBody>>,
    hooks: Vec<Arc<dyn lignin_sem::MemberResolutionHook>>,
    reductions: Vec<Arc<dyn lignin_sem::TypeReductionHook>>,
}

impl MemberLookup<'_> {
    fn lookup(
        &self,
        site: Ast,
        member: (Ast, SymbolId),
        args: &[Ty],
        values: &mut BTreeMap<Ast, Ty>,
        out: &mut Evidence,
    ) {
        use lignin_sem::{HookResolution, Resolution};
        let (recv, sym) = member;
        let graph = self.view.graph;
        let local = |ast| self.resolutions.as_ref()?.resolutions.get(&ast);
        let static_owner = self
            .type_receivers
            .get(&recv)
            .filter(|_| !values.contains_key(&recv));
        let mut ty = values
            .get(&recv)
            .cloned()
            .or_else(|| {
                static_owner.map(|&type_decl| Ty::Nominal {
                    type_decl,
                    args: Box::new([]),
                })
            })
            .or_else(|| {
                let Resolution::Exact(id) = local(recv)? else {
                    return None;
                };
                graph.decls.get(id)?.meta.type_term.clone()
            })
            .unwrap_or(Ty::Dynamic);
        let fault = |out: &mut Evidence, message: Box<str>| {
            out.handled.insert(site);
            out.push(
                "plugin_fault",
                Row(smallvec![
                    V::CanonicalAst(site),
                    V::Str(message.as_ref().into())
                ]),
            );
        };
        for hook in &self.reductions {
            salsa::Database::unwind_if_revision_cancelled(self.db);
            let result = hook.reduce_type(&ty, &self.context);
            salsa::Database::unwind_if_revision_cancelled(self.db);
            match result {
                Ok(reduced) => ty = reduced,
                Err(d) => {
                    fault(out, d.message);
                    return;
                }
            }
        }
        if let Some(owner) = base(&ty)
            && let Some([(target, member)]) = self
                .index
                .members
                .get(&owner)
                .and_then(|m| m.get(&sym))
                .map(Vec::as_slice)
            && (static_owner.is_none() || self.index.type_members.contains(target))
        {
            out.bindings.insert(site, *target);
            let params = self.index.params.get(&owner).map_or(&[][..], Vec::as_slice);
            let resolved =
                lignin_sem::subst_member_type(member, params, &ty, &mut FunctorBudget::default());
            if resolved != Ty::Dynamic {
                values.insert(site, resolved);
            }
            return;
        }
        if self.hooks.is_empty() || matches!(local(site), Some(Resolution::Exact(_))) {
            return;
        }
        let name = self.db.shared().interner.resolve(sym);
        for hook in &self.hooks {
            salsa::Database::unwind_if_revision_cancelled(self.db);
            let result = hook.resolve_member(&self.view, &ty, args, &name);
            salsa::Database::unwind_if_revision_cancelled(self.db);
            match result {
                HookResolution::Fallback => continue,
                HookResolution::PluginFault(d) => fault(out, d.message),
                HookResolution::Resolved(mut ids) => {
                    if ids.is_empty() {
                        continue;
                    }
                    ids.sort_unstable();
                    ids.dedup();
                    if ids.iter().any(|id| !graph.decls.contains_key(id)) {
                        fault(out, "unknown plugin declaration".into());
                    } else {
                        out.handled.insert(site);
                        if let [id] = ids.as_slice() {
                            let decl = &graph.decls[id];
                            out.bindings.insert(site, decl.canonical_ast_id);
                            if let Some(ty) = &decl.meta.type_term {
                                values.insert(site, ty.clone());
                            }
                        }
                    }
                }
            }
            break;
        }
    }
}

impl TypeIndex {
    pub fn evidence(&self, snap: &WorkspaceSnapshot, block: BoundaryBlockInput) -> Evidence {
        let db = &snap.db;
        let (file, boundary) = (*block.file_id(db), *block.boundary_id(db));
        let types = &db.shared().types;
        let strings = &db.shared().interner;
        let mut out = Evidence::default();
        let mut values = BTreeMap::<Ast, Ty>::new();
        if boundary == BoundaryId::ROOT {
            if let Some(root) = self.roots.get(&file) {
                values.clone_from(root);
            }
            for (id, members) in &self.members {
                let Some(&owner) = self.declarations.get(id).filter(|site| site.file == file)
                else {
                    continue;
                };
                for (&symbol, candidates) in members {
                    let status = if candidates.len() == 1 {
                        "Exact"
                    } else {
                        "Ambiguous"
                    };
                    for &(site, _) in candidates {
                        out.push(
                            "effective_type_member",
                            Row(smallvec![
                                V::CanonicalAst(owner),
                                V::Str(strings.resolve(symbol).as_ref().into()),
                                V::CanonicalAst(site),
                                V::Str(status.into())
                            ]),
                        );
                    }
                }
            }
        }
        let graph =
            crate::materialize_body_scope_graph(db, block, &body_scope_graph_query(db, block));
        // Builtins have a language-wide identity but no source declaration.
        // Keep them distinct from user declarations even when the names match.
        for (&local, &name) in &graph.literal_types {
            let key = format!(
                "\0builtin\0{}\0{}",
                block.language(db).0,
                strings.resolve(name)
            );
            let type_decl = types.declaration((
                lignin_base::CanonicalUnitKey::new(key),
                BoundaryId::ROOT,
                LocalNodeIndex(0),
            ));
            values.insert(
                Ast::new(file, boundary, local),
                Ty::Nominal {
                    type_decl,
                    args: Box::new([]),
                },
            );
        }
        let parameters = self.sites.get(&(file, boundary));
        let mut tracker = lignin_sem::NarrowingScopeTracker::new();
        let mut refs = BTreeMap::new();
        for r in &graph.graph.refs {
            refs.insert(r.canonical_ast_id, r);
        }
        if !refs.is_empty() || !graph.members.is_empty() || !graph.calls.is_empty() {
            let (sub, ids) = crate::expansion::analysis_block(db, block);
            let Some(lang) = db
                .shared()
                .languages
                .read()
                .get(block.language(db))
                .cloned()
            else {
                return out;
            };
            let Some(sem) = lang.semantic.as_ref() else {
                return out;
            };
            let cfg = sem.scope_config();
            let binding = |scope, name| {
                use lignin_sem::{Namespace, Resolution};
                match graph
                    .graph
                    .resolve_in_scope(scope, Namespace::Value, name, cfg, None)
                {
                    Resolution::Exact(id) => Some(id),
                    Resolution::Unresolved => {
                        if let Some((id, _)) = parameters.and_then(|m| m.get(&name)) {
                            return Some(*id);
                        }
                        let module = snap.interfaces().modules.get(&file)?;
                        let scope = module
                            .stub_entry_scopes
                            .get(&boundary)
                            .copied()
                            .unwrap_or(module.root_scope);
                        let Resolution::Exact(d) =
                            module
                                .graph
                                .resolve_in_scope(scope, Namespace::Value, name, cfg, None)
                        else {
                            return None;
                        };
                        let site = module.graph.decls.get(&d)?.canonical_ast_id;
                        let path = snap.vfs.entry(site.file)?.path.as_str();
                        Some(types.declaration((
                            lignin_base::CanonicalUnitKey::new(path),
                            site.boundary,
                            site.local,
                        )))
                    }
                    _ => None,
                }
            };
            for (&scope, (name, text)) in &graph.narrowings {
                if let Some(key) = binding(scope, *name) {
                    tracker.add_narrowing(scope, key, self.ty(file, text));
                }
            }
            let hooks = db.shared().member_hooks.read().clone();
            let reductions = db.shared().type_hooks.read().clone();
            let resolutions = (!hooks.is_empty() || !reductions.is_empty()).then(|| {
                crate::db::materialize_body_resolution(
                    db,
                    block,
                    &crate::db::body_semantic_resolution_query(db, block),
                )
            });
            let mut modules = Vec::new();
            if !reductions.is_empty() {
                let index = snap.interfaces();
                let unit = index.files.get(&file);
                for (&source, module) in &index.modules {
                    if source == file
                        || unit.is_some_and(|id| {
                            index.files.get(&source).is_some_and(|other| {
                                id == other
                                    || index
                                        .dependencies
                                        .get(id)
                                        .is_some_and(|deps| deps.contains(other))
                            })
                        })
                    {
                        modules.push(module.as_ref());
                    }
                }
            }
            let mut type_receivers = BTreeMap::new();
            if let Some(names) = self.names.get(&file) {
                for &(receiver, _) in graph.members.values() {
                    let mut path = Vec::new();
                    let mut root = receiver;
                    while let Some(&(parent, name)) = graph.members.get(&root) {
                        path.push(strings.resolve(name));
                        root = parent;
                    }
                    let Some(r) = refs.get(&root) else { continue };
                    if parameters.is_some_and(|p| p.contains_key(&r.name)) {
                        continue;
                    }
                    if let lignin_sem::Resolution::Exact(id) = graph.graph.resolve_ref(r, cfg)
                        && let Some(decl) = graph.graph.decls.get(&id)
                        && decl.meta.entity_kind == lignin_sem::EntityKind::Value
                        && !graph.imported_names.contains_key(&decl.canonical_ast_id)
                    {
                        continue;
                    }
                    path.push(strings.resolve(r.name));
                    let name = path
                        .iter()
                        .rev()
                        .map(|s| s.as_ref())
                        .collect::<Vec<&str>>()
                        .join(".");
                    if let Some(&owner) = names.get(&name) {
                        type_receivers.insert(receiver, owner);
                    }
                }
            }
            let lookup = MemberLookup {
                index: self,
                db,
                type_receivers,
                view: lignin_sem::LocalSemanticView {
                    control: db.hook_control(),
                    graph: &graph.graph,
                    cfg,
                },
                context: lignin_sem::TypeReductionContext {
                    control: db.hook_control(),
                    interfaces: &modules,
                },
                hooks,
                reductions,
                resolutions,
            };
            let invoked = graph.calls.values().copied().collect::<BTreeSet<_>>();
            let tree = crate::signature::Tree {
                arena: &sub.arena,
                ids: &ids,
                lang: &lang,
            };
            let ast = |node| {
                ids.local_of(node)
                    .map(|local| Ast::new(file, boundary, local))
            };
            let mut instantiations = BTreeMap::new();
            let mut locals = BTreeMap::new();
            let mut shadowed = BTreeSet::new();
            let mut stack = vec![(sub.node, false)];
            while let Some((node, exit)) = stack.pop() {
                let Some(site) = ast(node) else { continue };
                if !exit {
                    stack.push((node, true));
                    stack.extend(tree.children(node).rev().map(|c| (c, false)));
                    continue;
                }
                if let Some(r) = refs.get(&site) {
                    let key = binding(r.scope, r.name);
                    let ty = key
                        .and_then(|key| {
                            tracker
                                .narrowed_type_in_graph(&graph.graph, r.scope, key)
                                .or_else(|| locals.get(&key))
                        })
                        .or_else(|| parameters?.get(&r.name).map(|row| &row.1));
                    if let Some(t) = ty {
                        if *t != Ty::Dynamic {
                            values.insert(site, t.clone());
                        }
                    } else if !shadowed.contains(&r.name) {
                        let name = strings.resolve(r.name);
                        if let Some((_, func)) = self
                            .functions
                            .get(&file)
                            .and_then(|ns| ns.get(name.as_ref()))
                        {
                            if self
                                .callable_params
                                .contains_key(&types.intern(func.clone()))
                            {
                                values.insert(site, func.clone());
                            }
                        }
                    }
                }
                if let Some(write) = graph.writes.get(&site.local)
                    && let Some(key) = binding(write.scope, write.name)
                {
                    tracker.record_reassignment(write.scope, key);
                    shadowed.insert(write.name);
                    let source = write_source(&tree, node, write.context_manager).and_then(ast);
                    let mut ty = if let Some(annotation) = &write.annotation {
                        self.ty(file, annotation)
                    } else if let Some(inferred) = source.and_then(|s| values.get(&s)) {
                        inferred.clone()
                    } else if let Some((name, _)) = write.rhs.split_once('(') {
                        self.ty(file, name)
                    } else if cfg.language_name == "go"
                        && let Some((name, _)) = write.rhs.split_once('{')
                    {
                        let ty = self.ty(file, name.trim_start_matches('&'));
                        if name.starts_with('&') {
                            Ty::Wrapper {
                                kind: WrapperKind::Ptr,
                                inner: Box::new(ty),
                            }
                        } else {
                            ty
                        }
                    } else {
                        let sym = strings.intern(write.rhs.trim());
                        binding(write.scope, sym)
                            .and_then(|id| locals.get(&id))
                            .or_else(|| parameters?.get(&sym).map(|item| &item.1))
                            .cloned()
                            .unwrap_or(Ty::Dynamic)
                    };
                    if write.context_manager {
                        ty = self.context_value(&ty, strings.intern("__enter__"));
                    }
                    if ty != Ty::Dynamic
                        && let Some(decl) = graph.graph.decls.get(&key)
                        && decl.canonical_ast_id.boundary == boundary
                        && !locals.contains_key(&key)
                    {
                        values.insert(decl.canonical_ast_id, ty.clone());
                    }
                    locals.insert(key, ty);
                }
                if matches!(
                    tree.kind(node),
                    "IndexOrTypeArgsExpr" | "IndexListExpr" | "SubscriptExpr"
                ) && let (Some(lhs), Some(op)) =
                    (tree.child(node, "lhs"), tree.child(node, "op"))
                    && matches!(
                        tree.kind(lhs),
                        "NameExpr" | "SelectorOrTypeAssertExpr" | "AttrExpr"
                    )
                {
                    let head = tree.tokens(lhs).concat();
                    let first = strings.intern(head.split('.').next().unwrap_or(&head));
                    let shadow = shadowed.contains(&first)
                        || parameters.is_some_and(|p| p.contains_key(&first));
                    let visible = ast(lhs).and_then(|id| refs.get(&id));
                    let local_index = cfg.language_name == "go"
                        && visible.is_some_and(|r| {
                            use lignin_sem::GoIndexDisambiguation::*;
                            match graph
                                .graph
                                .disambiguate_go_index_or_type_args(r.scope, r.name, cfg)
                            {
                                IndexExpr(d) => graph.graph.decls.get(&d).is_none_or(|d| {
                                    !self.generic_functions.contains(&d.canonical_ast_id)
                                }),
                                Ambiguous(_) | DynamicUnknown => true,
                                _ => false,
                            }
                        });
                    if !shadow && !local_index {
                        let text = tree.tokens(op).concat();
                        if let Some(raw) = text.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
                            && let Some((target, ty, args)) = self.instantiate(file, &head, raw)
                        {
                            out.bindings.insert(site, target);
                            values.insert(site, ty);
                            instantiations.insert(site, args);
                        }
                    }
                }
                if let Some(&member) = graph.members.get(&site)
                    && !invoked.contains(&site)
                {
                    lookup.lookup(site, member, &[], &mut values, &mut out);
                }
                if let Some(&callee) = graph.calls.get(&site) {
                    let arguments = |values: &BTreeMap<Ast, Ty>| {
                        argument_sites(&tree, node, site)
                            .into_iter()
                            .map(|arg| {
                                arg.and_then(|id| values.get(&id))
                                    .cloned()
                                    .unwrap_or(Ty::Dynamic)
                            })
                            .collect::<Vec<_>>()
                    };
                    let mut args = None;
                    if let Some(&member) = graph.members.get(&callee) {
                        if !lookup.hooks.is_empty() {
                            args = Some(arguments(&values));
                        }
                        lookup.lookup(
                            callee,
                            member,
                            args.as_deref().unwrap_or_default(),
                            &mut values,
                            &mut out,
                        );
                    }
                    let explicit = instantiations.remove(&callee).unwrap_or_default();
                    let mut callable = values.get(&callee).cloned();
                    if let Some(ctor @ Ty::Nominal { .. }) = &callable
                        && out.bindings.contains_key(&callee)
                    {
                        values.insert(site, ctor.clone());
                    }
                    if callable.is_none()
                        && let Some(c) = ids.node_of(callee.local)
                        && !graph.members.contains_key(&callee)
                        && !matches!(
                            tree.kind(c),
                            "IndexOrTypeArgsExpr" | "IndexListExpr" | "SubscriptExpr"
                        )
                    {
                        let name = tree.tokens(c).concat();
                        let sym = strings.intern(&name);
                        if !shadowed.contains(&sym)
                            && parameters.is_none_or(|m| !m.contains_key(&sym))
                        {
                            if let Some((_, ty)) =
                                self.functions.get(&file).and_then(|ns| ns.get(&name))
                            {
                                callable = Some(ty.clone());
                            } else {
                                let ctor = self.ty(file, &name);
                                if ctor != Ty::Dynamic {
                                    values.insert(site, ctor);
                                }
                            }
                        }
                    }
                    if let Some(callee_ty @ Ty::Callable { .. }) = callable {
                        let params = self
                            .callable_params
                            .get(&types.intern(callee_ty.clone()))
                            .map_or(&[][..], Vec::as_slice);
                        let args = if params.is_empty() {
                            Vec::new()
                        } else {
                            args.unwrap_or_else(|| arguments(&values))
                        };
                        for (name, terms) in [
                            ("call_explicit_type", &explicit),
                            ("call_inferred_type", &args),
                        ] {
                            for (i, t) in terms.iter().enumerate() {
                                let tid = out.describe(self, types, t);
                                out.push(
                                    name,
                                    Row(smallvec![
                                        V::CanonicalAst(site),
                                        V::Int(i as i64),
                                        V::Type(tid)
                                    ]),
                                );
                            }
                        }
                        let receiver = graph
                            .members
                            .get(&callee)
                            .and_then(|(recv, _)| values.get(recv));
                        let ret = lignin_sem::subst_call_return_type(
                            &callee_ty,
                            params,
                            receiver,
                            &explicit,
                            &args,
                            &mut FunctorBudget::default(),
                        );
                        if ret != Ty::Dynamic {
                            values.insert(site, ret);
                        }
                    }
                }
            }
        }
        for (site, ty) in values {
            let tid = out.describe(self, types, &ty);
            out.push(
                "local_type_of",
                Row(smallvec![V::CanonicalAst(site), V::Type(tid)]),
            );
        }
        out
    }
}

impl DatalogBridge {
    pub(super) fn type_inputs(
        &mut self,
        snap: &WorkspaceSnapshot,
    ) -> lignin_ql::SemanticTypeInputs {
        let types = &snap.db.shared().types;
        let index = snap.interfaces().types(snap);
        let mut pack = |ast: Ast| {
            lignin_base::SessionAstId::pack(self.interns.intern(ast.file, ast.boundary), ast.local)
        };
        let mut inputs = lignin_ql::SemanticTypeInputs {
            member_types: index
                .member_types
                .iter()
                .map(|(&site, t)| (pack(site), t.clone()))
                .collect(),
            callable_params: index.callable_params.clone(),
            ..Default::default()
        };
        let explicit = pred_key("call_explicit_type", 3);
        let inferred = pred_key("call_inferred_type", 3);
        for (&(_, _, pk), (_, slice)) in &self.applied {
            let target = if pk == explicit {
                &mut inputs.explicit
            } else if pk == inferred {
                &mut inputs.inferred
            } else {
                continue;
            };
            for row in slice.rows.iter() {
                if let [V::CanonicalAst(call), V::Int(i), V::Type(tid)] = row
                    && let Ok(i) = usize::try_from(*i)
                    && i < slice.rows.len()
                    && let Some(t) = types.term(*tid)
                {
                    let args = target.entry(pack(*call)).or_default();
                    if args.len() <= i {
                        args.resize(i + 1, Ty::Dynamic);
                    }
                    args[i] = t;
                }
            }
        }
        inputs
    }
}
