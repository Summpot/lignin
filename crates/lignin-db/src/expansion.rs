//! Macro overlays are local to an analysis block. The original CST and import topology stay immutable.
use crate::{
    BoundaryBlockInput, LigninDb, WorkspaceSnapshot, materialize_ast_ids, materialize_green,
};
use lignin_base::{CanonicalAstId, LocalNodeIndex, TextRange, TextSize};
use lignin_sem::{ExpansionEntry, ExpansionMap, SemanticBuildCtx};
use lignin_syntax::{
    GreenSubtree, LocalAstIdMap, NodeOrigin, OverlayBuilder, compact_with_origin_map,
};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Debug, Default)]
pub struct ExpandedBlock {
    pub view: Option<(GreenSubtree, LocalAstIdMap)>,
    pub map: ExpansionMap,
    pub protected_calls: ExpansionMap,
    pub origins: BTreeMap<CanonicalAstId, CanonicalAstId>,
    pub faults: BTreeMap<CanonicalAstId, Box<str>>,
}

#[salsa::tracked(no_eq)]
pub(crate) fn expand(db: &dyn LigninDb, block: BoundaryBlockInput) -> Arc<ExpandedBlock> {
    let mut result = ExpandedBlock::default();
    let hooks = db.shared().macro_hooks.read().clone();
    if hooks.is_empty() {
        return Arc::new(result);
    }
    let Some(lang) = db
        .shared()
        .languages
        .read()
        .get(block.language(db))
        .cloned()
    else {
        return Arc::new(result);
    };
    let Some(sem) = lang.semantic else {
        return Arc::new(result);
    };
    let file = *block.file_id(db);
    let boundary = *block.boundary_id(db);
    let tree = materialize_green(db, block.subtree(db));
    let ids = materialize_ast_ids(db, block.ast_ids(db));
    let ctx = SemanticBuildCtx {
        file_id: file,
        boundary_id: boundary,
        ast_ids: &ids,
        interner: &db.shared().interner,
    };
    let body = sem.build_body_scope_graph(&ctx, &tree);
    if body.calls.is_empty() {
        return Arc::new(result);
    }
    let mut overlay = OverlayBuilder::new(file, boundary);
    let (offsets, _) = crate::workspace::node_offsets(&tree, 0, lang.syntax.as_ref(), |_| 0);
    for &site in body.calls.keys() {
        let Some(node) = ids.node_of(site.local) else {
            continue;
        };
        let call = GreenSubtree {
            arena: tree.arena.clone(),
            node,
        };
        for hook in &hooks {
            db.unwind_if_revision_cancelled();
            let expanded = hook.expand_macro(&call, lang.syntax.as_ref(), db.hook_control());
            db.unwind_if_revision_cancelled();
            let output = match expanded {
                Ok(output) => output,
                Err(d) => {
                    result.faults.insert(site, d.message);
                    break;
                }
            };
            let replacement = output.virtual_arena;
            if replacement.node == call.node && Arc::ptr_eq(&replacement.arena, &call.arena) {
                continue;
            }
            let start = offsets[node.0 as usize];
            let mut entry =
                output
                    .expansion_map
                    .entries()
                    .next()
                    .cloned()
                    .unwrap_or(ExpansionEntry {
                        expanded_id: site,
                        call_site: TextRange::new(
                            TextSize(start),
                            TextSize(start.saturating_add(call.text_len().0)),
                        ),
                        def_site: TextRange::empty(TextSize(0)),
                    });
            entry.expanded_id = site;
            result.protected_calls.register(entry);
            overlay.replace(site.local, replacement, false);
            break;
        }
    }
    if overlay.replacements.is_empty() {
        return Arc::new(result);
    }
    let (green, local, origins) = compact_with_origin_map(&tree, &ids, &overlay, |kind| {
        lang.syntax.static_token_text(kind)
    });
    let mut current = None;
    for (i, origin) in origins.origins.iter().enumerate() {
        let id = CanonicalAstId::new(file, boundary, LocalNodeIndex(i as u32));
        match origin {
            NodeOrigin::Preserved(old) => {
                result.origins.insert(id, *old);
                current = None;
            }
            NodeOrigin::ReplacedFrom { old_id, .. } => {
                current = Some(*old_id);
            }
            NodeOrigin::Synthesized => {}
        }
        if let Some(old) = current
            && let Some(source) = result.protected_calls.lookup(old)
        {
            result.origins.insert(id, old);
            result.map.register(ExpansionEntry {
                expanded_id: id,
                ..source.clone()
            });
        }
    }
    result.view = Some((green, local));
    Arc::new(result)
}

pub(crate) fn analysis_block(
    db: &dyn LigninDb,
    block: BoundaryBlockInput,
) -> (GreenSubtree, LocalAstIdMap) {
    if !db.shared().macro_hooks.read().is_empty()
        && let Some(view) = &expand(db, block).view
    {
        return view.clone();
    }
    (
        materialize_green(db, block.subtree(db)),
        materialize_ast_ids(db, block.ast_ids(db)),
    )
}

impl WorkspaceSnapshot {
    pub fn expansion(
        &self,
        file: lignin_base::FileId,
        boundary: lignin_base::BoundaryId,
    ) -> Option<Arc<ExpandedBlock>> {
        if self.db.shared().macro_hooks.read().is_empty() {
            return None;
        }
        let block = self.boundary_block_input(file, boundary)?;
        Some(expand(&self.db, block).clone())
    }
}
