//! Plan and validate coordinated rewrites against a workspace snapshot.
mod guards;
use crate::{DatalogSession, LigninDb, Workspace, WorkspaceSnapshot};
use lignin_base::{BoundaryId, CanonicalAstId, FileId, LanguageId, TextRange, TextSize};
use lignin_ql::{
    LigqProgram, NewlineFilterKind, PipelineStep, RewriteContext, RewritePlan, SourceEncodingGuard,
    build_rewrite_plan_from_engine, execute_rewrite_plan, generate_unified_diff,
};
use lignin_syntax::{GreenSubtree, LigninFileTree, LocalAstIdMap};
use std::{collections::BTreeMap, path::Path, sync::Arc};

pub type TargetFile = (FileId, std::path::PathBuf, LanguageId);

fn binding(snap: &WorkspaceSnapshot, id: CanonicalAstId) -> Option<String> {
    let lang = snap.file_skeleton_input(id.file)?.language(&snap.db);
    let syntax = snap.db.shared().languages.read().get(lang)?.syntax.clone();
    let text = |kind| syntax.static_token_text(kind);
    let expansion = snap.expansion(id.file, id.boundary);
    let stored;
    let (root, ids) = if let Some((tree, ids)) = expansion.as_ref().and_then(|e| e.view.as_ref()) {
        (tree, ids)
    } else if let Some(tree) = snap.tree(id.file) {
        if id.boundary == BoundaryId::ROOT {
            (&tree.live_root, tree.skeleton_ast_ids.as_ref())
        } else {
            let entry = tree.boundaries.find_by_id(id.boundary)?;
            (&entry.subtree, entry.ast_ids.as_ref())
        }
    } else {
        let block = snap.boundary_block_input(id.file, id.boundary)?;
        stored = (
            crate::materialize_green(&snap.db, block.subtree(&snap.db)),
            crate::materialize_ast_ids(&snap.db, block.ast_ids(&snap.db)),
        );
        (&stored.0, &stored.1)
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
    origins: &mut guards::Origins,
) -> Result<String, String> {
    let syntax = snap.db.shared().languages.read()[&lang].syntax.clone();
    let rules = syntax.rewrite_syntax();
    let newline_filter = if rules.layout {
        NewlineFilterKind::LayoutBlock
    } else if rules.asi {
        NewlineFilterKind::LexicalAsi
    } else {
        NewlineFilterKind::None
    };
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
        if let Some(mut plan) = plans.remove(&bid) {
            let ast_ids = LocalAstIdMap::build(bid, &root);
            let expansion = snap.expansion(file, bid);
            let frames = guards::indent_frames(snap, &*syntax, &plan);
            let indentation = |local| frames.get(&local).copied();
            let probe = |s: &str| syntax.raw_first_len(s);
            let ctx = RewriteContext {
                file_id: file,
                boundary_id: bid,
                file_path: &path.to_string_lossy(),
                root: &root,
                ast_ids: &ast_ids,
                static_text: &|kind| syntax.static_token_text(kind),
                encoding: SourceEncodingGuard::Utf8,
                newline_filter,
                target_indent: Some(&indentation),
                slot_metas: guards::slot_guards(&*syntax, &root, &ast_ids),
                node_bps: guards::parse_replacements(&*syntax, &mut plan),
                expansion_map: expansion.as_ref().map(|e| &e.protected_calls),
                hygiene_verifier: None,
                raw_lex_probe: Some(&probe),
            };
            let result = execute_rewrite_plan(&ctx, &plan).map_err(|e| e.to_string())?;
            origins.record(file, &result, &root, &ast_ids, syntax.as_ref());
            root = result.compacted;
            changed = true;
        }
        if bid == BoundaryId::ROOT {
            if !plans.is_empty() || !changes.is_empty() {
                return Err("unreachable rewrite target".to_owned());
            }
            return Ok(root.text(|kind| syntax.static_token_text(kind)));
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
    let plan = build_rewrite_plan_from_engine(
        &prog.rewrites,
        &session.engine,
        &session.bridge.interns,
        &|cid| binding(&snap, cid),
        &|file| {
            let lang = snap.file_skeleton_input(file)?.language(&snap.db);
            Some(snap.db.shared().languages.read().get(lang)?.syntax.clone())
        },
    )
    .map_err(|e| e.to_string())?;
    if plan.actions.is_empty() {
        return Ok(false);
    }
    let mut origins = guards::Origins::default();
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
        let src = rewrite_file(&snap, tree, *fid, path, *lang, plan, &mut origins)?;
        let old = snap.vfs.text(*fid).ok_or("missing source")?;
        if old.as_ref() != src {
            edits.push((
                *fid,
                TextRange::new(TextSize(0), TextSize(old.len() as u32)),
                src,
            ));
        }
    }
    if !plans.is_empty() {
        return Err("rewrite target is outside the writable source set".into());
    }
    if edits.is_empty() {
        return Ok(false);
    }
    let before = guards::SemanticState::capture(&snap, files)?;
    let old_snapshot = snap;
    for (file, range, source) in &edits {
        ws.edit_file(*file, *range, source);
    }
    let snap = ws.snapshot();
    for (file, _, _) in &edits {
        if let Some(d) = snap
            .diagnostics(*file)
            .iter()
            .find(|d| d.severity == lignin_base::Severity::Error)
        {
            return Err(format!(
                "invalid rewrite in {}: {}",
                snap.vfs.entry(*file).unwrap().path.as_str(),
                d.message
            ));
        }
        let tree = snap.tree(*file).ok_or("missing rewritten syntax tree")?;
        if tree.is_incomplete() {
            return Err(format!(
                "invalid rewrite in {}: incomplete syntax",
                snap.vfs.entry(*file).unwrap().path.as_str()
            ));
        }
        origins.reconcile(*file, &old_snapshot, &snap)?;
    }
    before.verify(
        &guards::SemanticState::capture(&snap, files)?,
        ws,
        &origins,
        &old_snapshot,
        &snap,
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
    plan_snapshot(&ws.snapshot(), files, prog)
}

pub fn plan_snapshot(
    snapshot: &WorkspaceSnapshot,
    files: &[TargetFile],
    prog: &LigqProgram,
) -> Result<Vec<FileChange>, String> {
    let ws = &mut snapshot.shadow_workspace()?;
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
        let old = before
            .load_or_verify_text(*fid)
            .map_err(|e| e.to_string())?;
        let src = after.load_or_verify_text(*fid).map_err(|e| e.to_string())?;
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
