use super::*;
use crate::{
    CanonicalUnitKey, ImportResolution, L2BodyFactsKey, L2SccInterfaceKey, SerializedSccInterface,
};
use lignin_base::{LocalNodeIndex, UnitId};

#[derive(Default)]
pub(super) struct Interfaces {
    typing: OnceLock<typing::TypeIndex>,
    exports: dashmap::DashMap<UnitId, Option<crate::project::ExportList>>,
    /// A stub describes the signature. Queries navigate to the matching implementation.
    pub anchors: BTreeMap<CanonicalAstId, CanonicalAstId>,
    /// Nested erased bodies are external children of the surrounding function.
    parents: BTreeMap<(FileId, BoundaryId), (BoundaryId, u32)>,
    pub files: BTreeMap<FileId, UnitId>,
    pub hashes: BTreeMap<UnitId, Digest32>,
    pub dependencies: BTreeMap<UnitId, BTreeSet<UnitId>>,
    contexts: BTreeMap<FileId, Digest32>,
    pub results: Vec<crate::SccInterfaceResult>,
    pub modules: BTreeMap<FileId, Arc<lignin_sem::ModuleInterfaceGraph>>,
    pub diagnostics: BTreeMap<FileId, Vec<Diagnostic>>,
}

fn digest_set(values: impl IntoIterator<Item = Digest32>) -> Digest32 {
    let mut values = values.into_iter().collect::<Vec<_>>();
    values.sort_unstable();
    let mut h = blake3::Hasher::new();
    for d in values {
        h.update(&d.0);
    }
    Digest32(*h.finalize().as_bytes())
}

pub(super) fn imported_unit(edge: &ImportResolution) -> Option<UnitId> {
    match edge {
        ImportResolution::Unit(id) => Some(*id),
        ImportResolution::StubShadowed { stub_unit, .. } => Some(*stub_unit),
        _ => None,
    }
}

impl WorkspaceSnapshot {
    pub fn scc_interfaces(&self) -> Vec<crate::SccInterfaceResult> {
        self.interfaces().results.clone()
    }

    pub(super) fn interfaces(&self) -> &Interfaces {
        self.interfaces.get_or_init(|| self.compute_interfaces())
    }

    fn compute_interfaces(&self) -> Interfaces {
        let mut index = Interfaces::default();
        let mut ranges = self
            .ranges
            .iter()
            .map(|(&(file, bid), r)| (file, r.start, std::cmp::Reverse(r.end), bid))
            .collect::<Vec<_>>();
        ranges.sort_unstable();
        let mut parents: Vec<(FileId, TextSize, BoundaryId, u32)> = Vec::new();
        for (file, start, std::cmp::Reverse(end), bid) in ranges {
            while parents
                .last()
                .is_some_and(|p| p.0 != file || start >= p.1 || end > p.1)
            {
                parents.pop();
            }
            if let Some((_, _, parent, ordinal)) = parents.last_mut() {
                index.parents.insert((file, bid), (*parent, *ordinal));
                *ordinal += 1;
            }
            parents.push((file, end, bid, 0));
        }
        let macros = !self.db.shared().macro_hooks.read().is_empty();
        for (&file, entry) in self.vfs.files() {
            if !macros && entry.preprocessed.is_none() {
                continue;
            }
            let mut context = blake3::Hasher::new();
            if let Some(view) = &entry.preprocessed {
                context.update(blake3::hash(view.text.as_bytes()).as_bytes());
                for &(generated, original) in &view.line_map {
                    context.update(&generated.to_le_bytes());
                    context.update(&original.to_le_bytes());
                }
            }
            if macros {
                for bid in self.boundary_ids_for_file(file) {
                    if let Some(expanded) = self.expansion(file, bid)
                        && let Some((tree, _)) = &expanded.view
                    {
                        context.update(&bid.0.to_le_bytes());
                        context.update(&tree.arena.structural_digest.0);
                    }
                }
            }
            index
                .contexts
                .insert(file, Digest32(*context.finalize().as_bytes()));
        }
        let Some(input) = self.layout else {
            return index;
        };
        let layout = input.layout(&self.db);
        let mut anchor_hashes = BTreeMap::new();
        for (name, &stub) in layout
            .stub_by_name
            .iter()
            .chain(&layout.third_party_stubs)
            .chain(&layout.stdlib_stubs)
        {
            let Some(&implementation) = layout.by_name.get(name) else {
                continue;
            };
            let mut locations = BTreeMap::new();
            for &file in layout.units[&implementation].files.iter() {
                let Some(sk) = self.file_skeleton_input(file) else {
                    continue;
                };
                anchor_hashes.insert(stub, sk.interface_digest(&self.db).0);
                for sig in sk
                    .signatures(&self.db)
                    .iter()
                    .filter(|s| s.import.is_none())
                {
                    let key = (&sig.owner, &sig.name, sig.is_type);
                    let site =
                        CanonicalAstId::new(file, BoundaryId::ROOT, LocalNodeIndex(sig.local));
                    locations
                        .entry(key)
                        .and_modify(|slot| *slot = None)
                        .or_insert(Some(site));
                }
            }
            for &file in layout.units[&stub].files.iter() {
                let Some(sk) = self.file_skeleton_input(file) else {
                    continue;
                };
                for sig in sk
                    .signatures(&self.db)
                    .iter()
                    .filter(|s| s.import.is_none())
                {
                    if let Some(&Some(site)) = locations.get(&(&sig.owner, &sig.name, sig.is_type))
                    {
                        index.anchors.insert(
                            CanonicalAstId::new(file, BoundaryId::ROOT, LocalNodeIndex(sig.local)),
                            site,
                        );
                    }
                }
            }
        }
        let shared = self.db.shared();
        let cache = shared.disk_cache.read().clone();
        let plugin = *shared.tier_b_plugin_digest.read();
        let mut own = BTreeMap::new();
        for (&id, unit) in &layout.units {
            let mut members = Vec::new();
            let edges = index.dependencies.entry(id).or_default();
            for &file in unit.files.iter().chain(unit.test_overlay_files.iter()) {
                index.files.insert(file, id);
                let Some(sk) = self.file_skeleton_input(file) else {
                    continue;
                };
                let mut h = blake3::Hasher::new();
                h.update(&sk.interface_digest(&self.db).0);
                if let Some(lang) = shared.languages.read().get(sk.language(&self.db)) {
                    h.update(&lang.syntax.digest().0);
                }
                for meta in sk
                    .boundary_metas(&self.db)
                    .iter()
                    .filter(|m| m.has_member_write)
                {
                    if let Some(block) = self.boundary_block_input(file, meta.boundary_id) {
                        let summary = crate::boundary_interface_summary(&self.db, block);
                        let contributions =
                            crate::portable::contributions(summary.clone(), &shared.interner);
                        if !contributions.is_empty() {
                            h.update(&meta.boundary_id.0.to_le_bytes());
                            h.update(
                                &rkyv::to_bytes::<rkyv::rancor::Error>(&contributions)
                                    .expect("serializable contributions"),
                            );
                        }
                    }
                }
                members.push(Digest32(*h.finalize().as_bytes()));
                let imports = crate::file_import_edges_query(&self.db, sk, input);
                edges.extend(imports.iter().filter_map(imported_unit).filter(|to| {
                    !unit.root_kind.is_external() || layout.units[to].root_kind.is_external()
                }));
                if !unit.root_kind.is_external() {
                    let mut missing = BTreeSet::new();
                    let mut check = |edge: &ImportResolution| {
                        if let ImportResolution::ExternalOpaque { canonical_name } = edge
                            && !canonical_name.0.is_empty()
                        {
                            missing.insert(canonical_name.clone());
                        }
                    };
                    imports.iter().for_each(&mut check);
                    for meta in sk.boundary_metas(&self.db).iter() {
                        if let Some(block) = self.boundary_block_input(file, meta.boundary_id) {
                            for spec in block.local_imports(&self.db).iter() {
                                check(&layout.resolve_import(&crate::ImportRequest {
                                    origin_unit: id,
                                    origin_file: file,
                                    specifier: spec.specifier.to_string(),
                                    specifier_sym: shared.interner.intern(&spec.specifier),
                                    relative_level: spec.relative_level,
                                    kind: crate::ImportKind::Module,
                                }));
                            }
                        }
                    }
                    for name in missing {
                        let ds = index.diagnostics.entry(file).or_insert_with(|| {
                            self.diagnostics
                                .get(&file)
                                .map(|d| d.to_vec())
                                .unwrap_or_default()
                        });
                        let mut d = Diagnostic::warning(
                            DiagnosticCode::EXTERNAL_OPAQUE,
                            format!(
                                "dependency '{}' is unavailable. External declarations are opaque",
                                name.0
                            ),
                            TextRange::empty(TextSize(0)),
                        );
                        d.severity = Severity::Info;
                        ds.push(d);
                    }
                }
            }
            let mut h = blake3::Hasher::new();
            h.update(&unit.language.0.to_le_bytes());
            if let Some(hash) = anchor_hashes.get(&id) {
                h.update(hash);
            }
            h.update(&unit.unit_layout_hash.to_le_bytes());
            h.update(&plugin.0);
            h.update(unit.canonical_name.0.as_bytes());
            h.update(&digest_set(members).0);
            own.insert(id, Digest32(*h.finalize().as_bytes()));
        }
        let sccs =
            crate::workspace_scc_graph_query(&self.db, input, Arc::new(index.dependencies.clone()));
        let groups = &sccs.groups;
        let group_of = &sccs.by_unit;
        let mut pending = vec![BTreeSet::new(); groups.len()];
        let mut dependents = vec![BTreeSet::new(); groups.len()];
        for (&id, edges) in &index.dependencies {
            let i = group_of[&id];
            for dep in edges {
                let j = group_of[dep];
                if i != j {
                    pending[i].insert(j);
                    dependents[j].insert(i);
                }
            }
        }
        let mut ready: BTreeSet<_> = pending
            .iter()
            .enumerate()
            .filter_map(|(i, d)| d.is_empty().then_some(i))
            .collect();
        while let Some(i) = ready.pop_first() {
            let group = &groups[i];
            let mut names = Vec::new();
            let mut signatures = BTreeMap::new();
            let mut contexts = Vec::new();
            let mut upstream = BTreeSet::new();
            for &id in group.0.iter() {
                let unit = &layout.units[&id];
                names.push(unit.canonical_name.0.to_string());
                contexts.extend(
                    unit.files
                        .iter()
                        .chain(unit.test_overlay_files.iter())
                        .filter_map(|file| index.contexts.get(file).copied()),
                );
                let (local, external): (BTreeSet<_>, BTreeSet<_>) = index.dependencies[&id]
                    .iter()
                    .copied()
                    .partition(|dep| group_of[dep] == i);
                let imports = external
                    .iter()
                    .map(|dep| index.hashes[dep])
                    .collect::<Vec<_>>();
                let signature = digest_set([own[&id], digest_set(imports.iter().copied())]);
                upstream.extend(imports);
                signatures.insert(id, (signature, local));
            }
            names.sort();
            let key = L2SccInterfaceKey {
                lignin_version: CACHE_VERSION,
                scc_members_l1_merkle: digest_set(signatures.values().map(|v| v.0)),
                tier_b_plugin_digest: plugin,
                scc_unit_layout_hash: layout.target_profile.layout_hash(),
                scc_macro_context_hash: if contexts.is_empty() {
                    Digest32::default()
                } else {
                    digest_set(contexts)
                },
                external_upstream_interface_hash: digest_set(upstream),
            };
            let files: Vec<_> = group
                .0
                .iter()
                .flat_map(|u| {
                    let unit = &layout.units[u];
                    unit.files
                        .iter()
                        .chain(unit.test_overlay_files.iter())
                        .copied()
                })
                .filter_map(|file| self.file_skeleton_input(file).map(|sk| (file, sk)))
                .collect();
            let saved = cache
                .as_ref()
                .and_then(|c| c.get_l2_scc_interface(key).ok().flatten())
                .filter(|v| v.key_units == names && v.modules.len() == files.len())
                .and_then(|row| {
                    let modules = row
                        .modules
                        .iter()
                        .map(|m| m.relocate(&self.vfs, &shared.interner))
                        .collect::<Option<BTreeMap<_, _>>>()?;
                    files
                        .iter()
                        .all(|(f, _)| modules.contains_key(f))
                        .then_some((row, modules))
                });
            let result = if let Some((row, modules)) = saved {
                crate::SccInterfaceResult {
                    key: group.clone(),
                    modules,
                    iterations: row.iterations as usize,
                    converged: row.converged,
                    interface_digest: Digest32(row.interface_digest),
                }
            } else {
                let result = crate::resolve_scc_interfaces_query(
                    &self.db,
                    input,
                    group.clone(),
                    Arc::new(signatures),
                    files
                        .iter()
                        .map(|&(file, sk)| {
                            (
                                sk,
                                sk.boundary_metas(&self.db)
                                    .iter()
                                    .filter(|meta| meta.has_member_write)
                                    .filter_map(|m| self.boundary_block_input(file, m.boundary_id))
                                    .collect(),
                            )
                        })
                        .collect(),
                );
                if let Some(cache) = &cache
                    && let Some(modules) = result
                        .modules
                        .iter()
                        .map(|(&f, m)| {
                            crate::portable::Module::pack(f, m, &self.vfs, &shared.interner)
                        })
                        .collect::<Option<Vec<_>>>()
                {
                    let _ = cache.put_l2_scc_interface(
                        key,
                        &SerializedSccInterface {
                            key_units: names,
                            modules,
                            iterations: result.iterations as u32,
                            converged: result.converged,
                            interface_digest: result.interface_digest.0,
                        },
                    );
                }
                result.as_ref().clone()
            };
            for &id in group.0.iter() {
                index.hashes.insert(id, result.interface_digest);
            }
            if !result.converged {
                for &(file, _) in &files {
                    let ds = index.diagnostics.entry(file).or_insert_with(|| {
                        self.diagnostics
                            .get(&file)
                            .map(|d| d.to_vec())
                            .unwrap_or_default()
                    });
                    ds.push(Diagnostic::warning(DiagnosticCode::INTERFACE_CYCLE,
                        format!("import cycle of {} modules reached the {}-round limit. Only converged declarations are available",group.0.len(),crate::MAX_CYCLE_ITERS),
                        TextRange::empty(TextSize(0))));
                }
            }
            index
                .modules
                .extend(result.modules.iter().map(|(&k, v)| (k, v.clone())));
            index.results.push(result);
            for &parent in &dependents[i] {
                pending[parent].remove(&i);
                if pending[parent].is_empty() {
                    ready.insert(parent);
                }
            }
        }
        index
    }
}

impl Interfaces {
    pub fn types(&self, snap: &WorkspaceSnapshot) -> &typing::TypeIndex {
        self.typing
            .get_or_init(|| typing::TypeIndex::build(snap, self))
    }

    pub fn dependents_of(&self, changed: &BTreeSet<FileId>) -> BTreeSet<UnitId> {
        if changed.is_empty() {
            return BTreeSet::new();
        }
        let mut reverse = BTreeMap::<UnitId, Vec<UnitId>>::new();
        for (&unit, edges) in &self.dependencies {
            for &dep in edges {
                reverse.entry(dep).or_default().push(unit);
            }
        }
        let mut stack = changed
            .iter()
            .filter_map(|file| self.files.get(file).copied())
            .collect::<Vec<_>>();
        let mut affected = BTreeSet::new();
        while let Some(unit) = stack.pop() {
            if affected.insert(unit)
                && let Some(parents) = reverse.get(&unit)
            {
                stack.extend(parents);
            }
        }
        affected
    }

    pub fn body_key(
        &self,
        snap: &WorkspaceSnapshot,
        file: FileId,
        core: Digest32,
        predicate_key: CanonicalPredicateKey,
    ) -> L2BodyFactsKey {
        let owner = self.files.get(&file);
        let dependencies = owner.and_then(|id| self.dependencies.get(id));
        let imports = digest_set(dependencies.into_iter().flatten().map(|id| self.hashes[id]));
        L2BodyFactsKey {
            file_l1_core_hash: core,
            own_scc_interface_hash: owner.map(|id| self.hashes[id]).unwrap_or_default(),
            body_imported_interfaces_hash: imports,
            unit_layout_hash: owner
                .and_then(|id| snap.layout()?.units.get(id))
                .map_or(0, |u| u.unit_layout_hash),
            tier_b_plugin_digest: *snap.db.shared().tier_b_plugin_digest.read(),
            macro_context_hash: self.contexts.get(&file).copied().unwrap_or_default(),
            predicate_key,
        }
    }

    pub fn local_imports(
        &self,
        snap: &WorkspaceSnapshot,
        file: FileId,
        bid: BoundaryId,
    ) -> BTreeMap<CanonicalUnitKey, Digest32> {
        let mut deps = BTreeMap::new();
        if let (Some(&unit), Some(layout), Some(block)) = (
            self.files.get(&file),
            snap.layout(),
            snap.boundary_block_input(file, bid),
        ) {
            for spec in block.local_imports(&snap.db).iter() {
                let resolution = layout.resolve_import(&crate::ImportRequest {
                    origin_unit: unit,
                    origin_file: file,
                    specifier: spec.specifier.to_string(),
                    specifier_sym: snap.db.shared().interner.intern(&spec.specifier),
                    relative_level: spec.relative_level,
                    kind: crate::ImportKind::Module,
                });
                if let Some(id) = imported_unit(&resolution) {
                    deps.insert(layout.units[&id].canonical_name.clone(), self.hashes[&id]);
                }
            }
        }
        deps
    }
}

impl Interfaces {
    fn imported_declaration(
        &self,
        snap: &WorkspaceSnapshot,
        source: FileId,
        spec: &lignin_syntax::RawImportSpec,
        name: lignin_base::SymbolId,
        star: bool,
    ) -> Option<CanonicalAstId> {
        let layout = snap.layout()?;
        let origin = *self.files.get(&source)?;
        let target = imported_unit(&layout.resolve_import(&crate::ImportRequest {
            origin_unit: origin,
            origin_file: source,
            specifier: spec.specifier.to_string(),
            specifier_sym: snap.db.shared().interner.intern(&spec.specifier),
            relative_level: spec.relative_level,
            kind: crate::ImportKind::Module,
        }))?;
        let unit = layout.units.get(&target)?;
        if star {
            let name = snap.db.shared().interner.resolve(name);
            let public = self.exports.entry(target).or_insert_with(|| {
                let Some(text) = unit
                    .files
                    .iter()
                    .find_map(|&f| snap.vfs.load_analysis_text(f).ok())
                else {
                    return unit.public_all.clone();
                };
                crate::project::extract_python_all(&text)
            });
            if !public.as_ref().map_or_else(
                || !name.starts_with('_'),
                |items| items.iter().any(|s| s.as_ref() == name.as_ref()),
            ) {
                return None;
            }
        }
        if unit.language == LanguageId::GO
            && !snap
                .db
                .shared()
                .interner
                .resolve(name)
                .chars()
                .next()?
                .is_uppercase()
        {
            return None;
        }
        let mut matches = BTreeSet::new();
        for &file in unit.files.iter() {
            let Some(sk) = snap.file_skeleton_input(file) else {
                continue;
            };
            for &(symbol, _, id) in sk.exported(&snap.db).iter() {
                if symbol == name {
                    matches.insert(self.anchors.get(&id).copied().unwrap_or(id));
                }
            }
        }
        if matches.len() == 1 {
            matches.first().copied()
        } else {
            None
        }
    }

    pub fn resolve_enclosing(
        &self,
        snap: &WorkspaceSnapshot,
        block: BoundaryBlockInput,
        mut slice: Arc<SessionAgnosticFactSlice>,
        typed: &typing::Evidence,
    ) -> Arc<SessionAgnosticFactSlice> {
        use lignin_ql::{SessionAgnosticRow, SessionAgnosticValue::CanonicalAst};
        let db = &snap.db;
        let file = *block.file_id(db);
        let boundary = *block.boundary_id(db);
        let graph =
            crate::materialize_body_scope_graph(db, block, &body_scope_graph_query(db, block));
        let call_targets = slice.predicate == lignin_ql::pred_key("call_target", 2);
        if (call_targets && graph.calls.is_empty())
            || (graph.graph.refs.is_empty() && graph.members.is_empty())
        {
            return slice;
        }
        let Some(lang) = db
            .shared()
            .languages
            .read()
            .get(block.language(db))
            .cloned()
        else {
            return slice;
        };
        let Some(sem) = lang.semantic.as_ref() else {
            return slice;
        };
        let resolution = crate::db::materialize_body_resolution(
            db,
            block,
            &crate::db::body_semantic_resolution_query(db, block),
        );
        let mut bindings = BTreeMap::new();
        for (&id, res) in &resolution.resolutions {
            if let lignin_sem::Resolution::Exact(local) = res
                && let Some(decl) = graph.graph.decls.get(local)
            {
                bindings.insert(id, decl.canonical_ast_id);
            }
        }
        let enclosing = if boundary == BoundaryId::ROOT {
            None
        } else {
            snap.module_interface(file)
        };
        let mut package = BTreeMap::<_, BTreeSet<_>>::new();
        if *block.language(db) == LanguageId::GO
            && let Some(unit) = self
                .files
                .get(&file)
                .and_then(|id| snap.layout()?.units.get(id))
        {
            for &other in unit.files.iter().filter(|&&id| id != file) {
                if let Some(sk) = snap.file_skeleton_input(other) {
                    for &(name, ns, cid) in sk.exported(&snap.db).iter() {
                        package.entry((name, ns)).or_default().insert(cid);
                    }
                }
            }
        }
        let mut ancestors = Vec::new();
        let mut top = boundary;
        while let Some(&(parent, ordinal)) = self.parents.get(&(file, top)) {
            let Some(input) = snap.boundary_block_input(file, parent) else {
                break;
            };
            let outer =
                crate::materialize_body_scope_graph(db, input, &body_scope_graph_query(db, input));
            let scope = outer
                .external_scopes
                .get(&ordinal)
                .copied()
                .unwrap_or(outer.entry_port);
            ancestors.push((outer, scope));
            top = parent;
        }
        let root = std::cell::OnceCell::new();
        let root_graph = || {
            root.get_or_init(|| {
                let b = snap.boundary_block_input(file, BoundaryId::ROOT)?;
                Some(crate::materialize_body_scope_graph(
                    db,
                    b,
                    &body_scope_graph_query(db, b),
                ))
            })
            .as_ref()
        };
        'refs: for r in &graph.graph.refs {
            if !matches!(
                graph.graph.resolve_ref(r, sem.scope_config()),
                lignin_sem::Resolution::Unresolved
            ) {
                continue;
            }
            let mut target = None;
            let global = graph.name_jumps.get(&r.name) == Some(&lignin_sem::EdgeLabel::GlobalJmp);
            let nonlocal =
                graph.name_jumps.get(&r.name) == Some(&lignin_sem::EdgeLabel::NonlocalJmp);
            if !global {
                for (outer, scope) in &ancestors {
                    let mut reference = r.clone();
                    reference.scope = *scope;
                    match outer.graph.resolve_ref(&reference, sem.scope_config()) {
                        lignin_sem::Resolution::Exact(id) => {
                            target = outer.graph.decls.get(&id).map(|d| d.canonical_ast_id);
                            break;
                        }
                        lignin_sem::Resolution::Unresolved => {}
                        _ => continue 'refs,
                    }
                }
            }
            if target.is_none()
                && let Some(module) = &enclosing
            {
                let mut outer = r.clone();
                outer.scope = if global {
                    module.root_scope
                } else {
                    module
                        .stub_entry_scopes
                        .get(&top)
                        .copied()
                        .unwrap_or(module.root_scope)
                };
                match module.graph.resolve_ref(&outer, sem.scope_config()) {
                    lignin_sem::Resolution::Exact(id) => {
                        if let Some(d) = module.graph.decls.get(&id)
                            && (!nonlocal || d.scope != module.root_scope)
                        {
                            target = Some(d.canonical_ast_id);
                        }
                    }
                    lignin_sem::Resolution::Unresolved => {}
                    _ => continue,
                }
            }
            if target.is_none()
                && !nonlocal
                && sem.scope_config().allows(lignin_sem::EdgeLabel::StarImp)
                && let Some(body) = root_graph()
            {
                let stars = body
                    .star_imports
                    .iter()
                    .filter_map(|spec| self.imported_declaration(snap, file, spec, r.name, true))
                    .collect::<BTreeSet<_>>();
                if stars.len() == 1 {
                    target = stars.first().copied();
                }
            }
            if target.is_none()
                && let Some(decls) = package.get(&(r.name, r.namespace as u8))
                && decls.len() == 1
            {
                target = decls.first().copied();
            }
            if let Some(cid) = target {
                bindings.insert(r.canonical_ast_id, cid);
            }
        }
        let imported = |id: CanonicalAstId| {
            if id.file != file {
                return None;
            }
            if id.boundary == boundary {
                return graph.imported_names.get(&id).cloned();
            }
            if id.boundary != BoundaryId::ROOT {
                return ancestors
                    .iter()
                    .find_map(|(outer, _)| outer.imported_names.get(&id).cloned());
            }
            root_graph()?.imported_names.get(&id).cloned()
        };
        for (&id, &(receiver, name)) in &graph.members {
            if typed.handled.contains(&id) {
                continue;
            }
            if !matches!(
                resolution.resolutions.get(&id),
                None | Some(
                    lignin_sem::Resolution::DynamicUnknown | lignin_sem::Resolution::Unresolved
                )
            ) {
                continue;
            }
            let mut base = receiver;
            let mut path = Vec::new();
            while let Some(&(parent, symbol)) = graph.members.get(&base) {
                path.push(db.shared().interner.resolve(symbol));
                base = parent;
            }
            let Some((mut spec, item)) = bindings.get(&base).copied().and_then(imported) else {
                continue;
            };
            if let Some(symbol) = item {
                let name = db.shared().interner.resolve(symbol);
                spec.specifier = if spec.specifier.is_empty() {
                    name.as_ref().into()
                } else {
                    format!("{}.{name}", spec.specifier).into()
                };
            }
            if !path.is_empty() {
                let suffix = path
                    .iter()
                    .rev()
                    .map(|s| s.as_ref())
                    .collect::<Vec<&str>>()
                    .join(".");
                if !spec.specifier.ends_with(&format!(".{suffix}")) {
                    continue;
                }
            }
            if let Some(target) = self.imported_declaration(snap, file, &spec, name, false) {
                bindings.insert(id, target);
            }
        }
        bindings.extend(typed.bindings.iter().map(|(&site, &target)| (site, target)));
        if slice.predicate == lignin_ql::pred_key("unresolved_member_access", 3) {
            let rows=slice.rows.iter().filter(|row|!matches!(row.first(),Some(CanonicalAst(id)) if bindings.contains_key(id)))
                .map(|r|SessionAgnosticRow(r.iter().cloned().collect())).collect::<Vec<_>>();
            Arc::make_mut(&mut slice).rows = rows.into();
            return slice;
        }
        if slice.predicate == lignin_ql::pred_key("resolved_member_access", 3) {
            let rows = graph
                .members
                .iter()
                .filter_map(|(&site, &(recv, _))| {
                    let target = *bindings.get(&site)?;
                    Some(SessionAgnosticRow(smallvec::smallvec![
                        CanonicalAst(site),
                        CanonicalAst(recv),
                        CanonicalAst(target)
                    ]))
                })
                .collect::<Vec<_>>();
            Arc::make_mut(&mut slice).rows = rows.into();
            return slice;
        }
        let row = |src, dst| {
            SessionAgnosticRow(smallvec::smallvec![CanonicalAst(src), CanonicalAst(dst)])
        };
        let mut additions: Vec<_> = if call_targets {
            graph
                .calls
                .iter()
                .filter_map(|(&site, callee)| {
                    let mut target = *bindings.get(callee)?;
                    if let Some((spec, original)) = imported(target) {
                        target = self.imported_declaration(snap, file, &spec, original?, false)?;
                    }
                    Some(row(site, target))
                })
                .collect()
        } else {
            bindings
                .into_iter()
                .map(|(src, dst)| row(src, dst))
                .collect()
        };
        if !additions.is_empty() {
            additions.extend(
                slice
                    .rows
                    .iter()
                    .map(|row| SessionAgnosticRow(row.iter().cloned().collect())),
            );
            additions.sort_unstable();
            additions.dedup();
            Arc::make_mut(&mut slice).rows = additions.into();
        }
        slice
    }
}
