use super::Frontend;
use super::fixture::{Change, Edit};
use super::timing::{Measurement, Timings};
use lignin_syntax::incremental::{LiveDigestCache, patch_live_root_external};
use lignin_syntax::{BoundaryReuseCtx, LigninFileTree};
use serde::Serialize;
use std::hint::black_box;
use std::sync::Arc;
use tree_sitter::{Parser, Tree};

#[derive(Serialize)]
pub struct Edits {
    pub timing: Measurement,
    pub lignin_leaf_edits: usize,
    pub lignin_list_edits: usize,
}

// Keep the same syntax operations as Workspace::edit_file, without source
// buffer copies, VFS publication, database inputs or semantic analysis.
struct Live<'a> {
    frontend: &'a Frontend,
    tree: LigninFileTree,
    cache: LiveDigestCache,
}

impl Live<'_> {
    fn apply(&mut self, source: &str, change: &Edit) -> bool {
        let edit = &change.lignin;
        let table = &self.tree.boundaries;
        if let Some(updated) = table.reparse_leaf(source, edit, self.frontend.parser.parse_boundary)
            && let Some(old) = table.find_by_id(updated.id)
            && patch_live_root_external(
                &mut self.tree.live_root,
                &old.subtree,
                updated.subtree.clone(),
                &mut self.cache,
            )
            .is_some()
        {
            Arc::make_mut(&mut self.tree.boundaries).replace_leaf(updated);
            return true;
        }
        let reuse = BoundaryReuseCtx::new(&self.tree, edit.range, edit.delta_bytes());
        self.tree = (self.frontend.parse)(source, reuse.as_ref());
        false
    }

    fn verify(&self, source: &str, parser: &mut Parser, ts: &Tree) -> Result<(), String> {
        let full = (self.frontend.parse)(source, None);
        let fresh = parser.parse(source, None).unwrap();
        let name = self.frontend.parser.name;
        if !self.frontend.clean(&self.tree, source)
            || !self.frontend.clean(&full, source)
            || self.tree.live_root.arena.structural_digest != full.live_root.arena.structural_digest
            || self.tree.erased_skeleton.arena.structural_digest
                != full.erased_skeleton.arena.structural_digest
            || !crate::verify_lir::same_identities(&self.tree, &full)
        {
            return Err(format!(
                "{name}: incremental Lignin tree differs from clean full parse"
            ));
        }
        if ts.root_node().has_error()
            || fresh.root_node().has_error()
            || ts.root_node().range() != fresh.root_node().range()
            || ts.root_node().descendant_count() != fresh.root_node().descendant_count()
            || ts.changed_ranges(&fresh).next().is_some()
        {
            return Err(format!(
                "{name}: incremental Tree-sitter tree differs from clean full parse"
            ));
        }
        Ok(())
    }
}

fn update_ts(parser: &mut Parser, tree: &mut Tree, source: &str, edit: &Edit) {
    tree.edit(&edit.ts);
    *tree = parser.parse(source, Some(tree)).unwrap();
}

pub fn measure(
    frontend: &Frontend,
    parser: &mut Parser,
    source: &str,
    changes: &[Change],
    pairs: usize,
) -> Result<Edits, String> {
    let mut live = Live {
        frontend,
        tree: (frontend.parse)(source, None),
        cache: LiveDigestCache::default(),
    };
    let mut ts = parser.parse(source, None).unwrap();
    // Warm up and verify every distinct edit and its inverse outside the timers.
    for change in changes {
        for (edit, next) in change.steps(source) {
            live.apply(next, edit);
            update_ts(parser, &mut ts, next, edit);
            live.verify(next, parser, &ts)?;
        }
    }
    let mut timings = Timings::default();
    let mut leaf_edits = 0;
    let mut list_edits = 0;
    for change in changes.iter().cycle().take(pairs) {
        for (edit, next) in change.steps(source) {
            let mut leaf = false;
            timings.pair(
                || {
                    leaf = live.apply(black_box(next), edit);
                    black_box(&live.tree);
                },
                || {
                    update_ts(parser, &mut ts, black_box(next), edit);
                    black_box(&ts);
                },
            );
            leaf_edits += usize::from(leaf);
            list_edits += usize::from(
                live.tree
                    .boundaries
                    .list
                    .as_ref()
                    .is_some_and(|l| l.reparsed_items.is_some()),
            );
        }
    }
    live.verify(source, parser, &ts)?;
    Ok(Edits {
        timing: timings.summarize(None),
        lignin_leaf_edits: leaf_edits,
        lignin_list_edits: list_edits,
    })
}
