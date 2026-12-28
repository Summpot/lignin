mod guards;
use super::{TargetFile, go_ast, lig_ast, py_ast};
use lignin_base::{BoundaryId, CanonicalAstId, FileId, LanguageId, TextRange, TextSize};
use lignin_db::{DatalogSession, Workspace, WorkspaceSnapshot};
use lignin_ql::{
    LigqProgram, NewlineFilterKind, PipelineStep, RewriteContext, RewritePlan, SourceEncodingGuard,
    build_rewrite_plan_from_engine, execute_rewrite_plan, generate_unified_diff,
};
use lignin_syntax::{GreenSubtree, LigninFileTree, LocalAstIdMap, StaticTokenTextFn};
use std::{collections::BTreeMap, path::Path, sync::Arc};

fn language(lang: LanguageId) -> Option<(StaticTokenTextFn, NewlineFilterKind)> {
    match lang.0 {
        0 => Some((lig_ast::static_token_text, NewlineFilterKind::None)),
        1 => Some((py_ast::static_token_text, NewlineFilterKind::LayoutBlock)),
        2 => Some((go_ast::static_token_text, NewlineFilterKind::LexicalAsi)),
        _ => None,
    }
}

fn binding(
    snap: &WorkspaceSnapshot,
    langs: &BTreeMap<FileId, LanguageId>,
    id: CanonicalAstId,
) -> Option<String> {
    let tree = snap.tree(id.file)?;
    let (text, _) = language(langs[&id.file])?;
    let expansion = snap.expansion(id.file, id.boundary);
    let (root, ids) = if let Some((tree, ids)) = expansion.as_ref().and_then(|e| e.view.as_ref()) {
        (tree, ids)
    } else if id.boundary == BoundaryId::ROOT {
        (&tree.live_root, tree.skeleton_ast_ids.as_ref())
    } else {
        let entry = tree.boundaries.find_by_id(id.boundary)?;
        (&entry.subtree, entry.ast_ids.as_ref())
    };
    if id.local.0 & 0x4000_0000 != 0 {
        let idx = id.local.0 & !0x4000_0000;
        root.arena.tokens.get(idx as usize)?;
        return Some(root.arena.token_str(idx, text).to_owned());
    }
    let sub = GreenSubtree {
        arena: root.arena.clone(),
        node: ids.node_of(id.local)?,
    };
    Some(sub.text(text).trim().to_owned())
}

fn rewrite_file(
    snap: &WorkspaceSnapshot,
    tree: &LigninFileTree,
    file: FileId,
    path: &Path,
    lang: LanguageId,
    mut plans: BTreeMap<BoundaryId, RewritePlan>,
) -> Result<String, String> {
    let (static_text, newline_filter) =
        language(lang).ok_or("rewrite requires a typed syntax adapter")?;
    let mut blocks: Vec<_> = tree.boundaries.entries.iter().collect();
    blocks.sort_by_key(|e| e.lex_range.len().0);
    let mut changes = BTreeMap::new();
    let key = |s: &GreenSubtree| (Arc::as_ptr(&s.arena), s.node);
    let roots = blocks
        .into_iter()
        .map(|b| (b.id, &b.subtree))
        .chain(std::iter::once((BoundaryId::ROOT, &tree.live_root)));
    for (bid, original) in roots {
        let mut root = original.clone();
        let mut changed = false;
        let mut cache = Default::default();
        for child in &original.arena.externals {
            if let Some(new) = changes.remove(&key(child)) {
                lignin_syntax::incremental::patch_live_root_external(
                    &mut root, child, new, &mut cache,
                )
                .ok_or("missing external block")?;
                changed = true;
            }
        }
        if let Some(plan) = plans.remove(&bid) {
            let ast_ids = LocalAstIdMap::build(bid, &root);
            let expansion = snap.expansion(file, bid);
            let frames = guards::indent_frames(snap, lang, &plan);
            let indentation = |local| frames.get(&local).copied();
            let probe = guards::raw_probe(lang);
            let ctx = RewriteContext {
                file_id: file,
                boundary_id: bid,
                file_path: &path.to_string_lossy(),
                root: &root,
                ast_ids: &ast_ids,
                static_text,
                encoding: SourceEncodingGuard::Utf8,
                newline_filter,
                target_indent: Some(&indentation),
                slot_metas: guards::slot_guards(lang, &root, &ast_ids),
                node_bps: guards::replacement_bps(lang, &plan),
                expansion_map: expansion.as_ref().map(|e| &e.protected_calls),
                hygiene_verifier: None,
                raw_lex_probe: Some(&probe),
            };
            root = execute_rewrite_plan(&ctx, &plan)
                .map_err(|e| e.to_string())?
                .compacted;
            changed = true;
        }
        if bid == BoundaryId::ROOT {
            if !plans.is_empty() || !changes.is_empty() {
                return Err("unreachable rewrite target".to_owned());
            }
            return Ok(root.text(static_text));
        }
        if changed {
            changes.insert(key(original), root);
        }
    }
    Err("missing file root".to_owned())
}

fn stage(
    ws: &mut Workspace,
    files: &[TargetFile],
    program: &LigqProgram,
    rule: Option<&str>,
) -> Result<bool, String> {
    let mut prog = program.clone();
    if let Some(name) = rule {
        prog.rewrites.retain(|r| r.name == name);
        if prog.rewrites.is_empty() {
            return Err(format!("unknown rewrite {name}"));
        }
    }
    prog.queries.clear();
    let snap = ws.snapshot();
    let session = DatalogSession::run_program(&snap, &prog).map_err(|e| e.to_string())?;
    let langs = files.iter().map(|(f, _, l)| (*f, *l)).collect();
    let plan = build_rewrite_plan_from_engine(
        &prog.rewrites,
        &session.engine,
        &session.bridge.interns,
        &|cid| binding(&snap, &langs, cid),
    )
    .map_err(|e| e.to_string())?;
    if plan.actions.is_empty() {
        return Ok(false);
    }
    let exemptions = guards::collect_exemptions(&snap, &plan);
    let mut plans = BTreeMap::<_, BTreeMap<_, RewritePlan>>::new();
    for mut action in plan.actions {
        let target = match &mut action {
            lignin_ql::RewriteAction::Replace { target, .. }
            | lignin_ql::RewriteAction::Delete { target } => target,
            lignin_ql::RewriteAction::InsertBefore { anchor, .. }
            | lignin_ql::RewriteAction::InsertAfter { anchor, .. } => anchor,
        };
        if let Some(expanded) = snap.expansion(target.file, target.boundary)
            && expanded.view.is_some()
        {
            if expanded.map.is_macro_synthesized(*target) {
                return Err("cannot rewrite a macro expansion".into());
            }
            *target = *expanded
                .origins
                .get(target)
                .ok_or("missing source for expanded node")?;
        }
        let id = *target;
        plans
            .entry(id.file)
            .or_default()
            .entry(id.boundary)
            .or_default()
            .actions
            .push(action);
    }
    let mut edits = Vec::new();
    for (fid, path, lang) in files {
        let Some(plan) = plans.remove(fid) else {
            continue;
        };
        if !snap.vfs.allows_rewrite(*fid) {
            return Err(format!(
                "refusing to rewrite non-UTF-8 or read-only file {}",
                path.display()
            ));
        }
        let tree = snap.tree(*fid).ok_or("missing file tree")?;
        if !tree.diagnostics.is_empty() {
            return Err(format!("{} has syntax errors", path.display()));
        }
        let src = rewrite_file(&snap, tree, *fid, path, *lang, plan)?;
        let old = snap.vfs.text(*fid).ok_or("missing source")?;
        if old.as_ref() != src {
            edits.push((
                *fid,
                TextRange::new(TextSize(0), TextSize(old.len() as u32)),
                src,
            ));
        }
    }
    if edits.is_empty() {
        return Ok(false);
    }
    let before = guards::SemanticState::capture(&snap, files)?;
    drop(snap);
    for (file, range, source) in &edits {
        ws.edit_file(*file, *range, source);
    }
    let snap = ws.snapshot();
    for (file, _, _) in &edits {
        if let Some(d) = snap.diagnostics(*file).first() {
            return Err(format!(
                "invalid rewrite in {}: {}",
                snap.vfs.entry(*file).unwrap().path.as_str(),
                d.message
            ));
        }
    }
    before.verify(
        &guards::SemanticState::capture(&snap, files)?,
        ws,
        &exemptions,
    )?;
    Ok(true)
}

fn pipeline(
    ws: &mut Workspace,
    files: &[TargetFile],
    prog: &LigqProgram,
    steps: &[PipelineStep],
) -> Result<bool, String> {
    let mut changed = false;
    for step in steps {
        match step {
            PipelineStep::Rewrite(name) => changed |= stage(ws, files, prog, Some(name))?,
            PipelineStep::Fixpoint { max_iters, steps } => {
                for _ in 0..*max_iters {
                    if !pipeline(ws, files, prog, steps)? {
                        break;
                    }
                    changed = true;
                }
            }
        }
    }
    Ok(changed)
}

pub struct FileChange {
    pub file: FileId,
    pub path: std::path::PathBuf,
    pub text: Arc<str>,
    pub diff: String,
}

pub fn plan(
    ws: &mut Workspace,
    files: &[TargetFile],
    prog: &LigqProgram,
) -> Result<Vec<FileChange>, String> {
    let before = ws.snapshot().vfs;
    if prog.pipelines.is_empty() {
        stage(ws, files, prog, None)?;
    }
    for steps in &prog.pipelines {
        pipeline(ws, files, prog, steps)?;
    }
    let after = ws.snapshot().vfs;
    let mut changes = Vec::new();
    for (fid, path, _) in files {
        let old = before.text(*fid).ok_or("missing original source")?;
        let src = after.text(*fid).ok_or("missing updated source")?;
        if src == old {
            continue;
        }
        changes.push(FileChange {
            file: *fid,
            path: path.clone(),
            diff: generate_unified_diff(&path.to_string_lossy(), &old, &src),
            text: src,
        });
    }
    Ok(changes)
}
