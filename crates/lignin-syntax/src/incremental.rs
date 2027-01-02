//! Tier 1 reparses a single block. In Tier 2 a generated parser can restart
//! at an indexed list item, or reparse the file while skipping reusable blocks.

mod list;
pub use list::{ListIndex, ListTrace, ListWindow};

use std::sync::Arc;

use lignin_base::{BoundaryId, RuleId, TextRange, TextSize};

use crate::ast_id::{
    BoundaryEntry, BoundaryTable, BoundaryTermination, LocalAstIdMap, ParseBoundaryState,
    RawImportSpec,
};
use crate::green::GreenSubtree;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub range: TextRange,
    pub replacement: String,
}

impl TextEdit {
    pub fn delta_bytes(&self) -> isize {
        self.replacement.len() as isize - self.range.len().0 as isize
    }

    pub fn apply(&self, source: &str) -> String {
        let start = self.range.start().0 as usize;
        let end = self.range.end().0 as usize;
        let mut out = String::with_capacity(source.len() + self.replacement.len());
        out.push_str(&source[..start]);
        out.push_str(&self.replacement);
        out.push_str(&source[end..]);
        out
    }
}

/// Reuse is only valid for a previous tree without diagnostics.
pub struct BoundaryReuseCtx {
    pub previous: crate::LigninFileTree,
    pub range: TextRange,
    pub delta: isize,
}

impl BoundaryReuseCtx {
    pub fn new(previous: &crate::LigninFileTree, range: TextRange, delta: isize) -> Option<Self> {
        previous.diagnostics.is_empty().then(|| Self {
            previous: previous.clone(),
            range,
            delta,
        })
    }
}

/// Result of reparsing one block.
#[derive(Clone, Debug)]
pub struct BoundaryReparseResult {
    pub subtree: GreenSubtree,
    pub ast_ids: Arc<LocalAstIdMap>,
    pub new_end: TextSize,
    pub exit_state: ParseBoundaryState,
    /// Furthest lexer dependency relative to the start of this block.
    pub read_through: TextSize,
    pub popped_col: Option<u32>,
    pub has_member_write: bool,
    pub local_imports: Box<[RawImportSpec]>,
    pub diagnostics: Box<[lignin_base::Diagnostic]>,
}

/// Outcome of a Tier 1 reparse.
#[derive(Clone, Debug)]
pub enum Tier1Outcome {
    /// All three invariants hold. Update this `BoundaryBlockInput` and refresh the skeleton if
    /// `skeleton_dirty` is set.
    Applied {
        boundary_id: BoundaryId,
        skeleton_dirty: bool,
        updated_entry: BoundaryEntry,
    },
    /// Try an enclosing boundary or switch to Tier 2 if an invariant fails.
    Escalate { reason: &'static str },
}

/// Tries Tier 1 reparsing from the innermost boundary outwards. A replacement must preserve the
/// adjusted span, parser exit state and termination conditions.
pub fn reparse_tier1<F>(
    new_source: &str,
    table: &BoundaryTable,
    edit: &TextEdit,
    mut reparse_fn: F,
) -> Tier1Outcome
where
    F: FnMut(RuleId, &str, &ParseBoundaryState) -> BoundaryReparseResult,
{
    let covering = table.find_covering_inner_to_outer(edit.range);
    if covering.is_empty() {
        return Tier1Outcome::Escalate {
            reason: "no covering boundary",
        };
    }
    let delta = edit.delta_bytes();
    let mut last_reason = "span invariant violated";

    for target in covering {
        if target.entry_state.requires_full_parse || target.exit_state.requires_full_parse {
            last_reason = "boundary depends on a surrounding parse";
            continue;
        }
        let expected_end = (target.lex_range.end().0 as isize + delta) as isize;
        if expected_end < target.lex_range.start().0 as isize
            || expected_end as usize > new_source.len()
        {
            last_reason = "edit shrinks boundary out of bounds";
            continue;
        }
        let slice_start = target.lex_range.start().0 as usize;
        let slice_end = expected_end as usize;
        let Some(body) = new_source.get(slice_start..slice_end) else {
            continue;
        };
        if target.lex_range.start() == edit.range.start()
            || target.lex_range.end() == edit.range.end()
            || !target.subtree.arena.externals.is_empty()
        {
            last_reason = "boundary edge or nested boundary changed";
            continue;
        }

        // A delimiter removed inside the block may now close in the next
        // declaration. A hard EOF at slice_end can make a shorter token win.
        let res = reparse_fn(
            target.rule_id,
            &new_source[slice_start..],
            &target.entry_state,
        );

        if !res.diagnostics.is_empty()
            || res.subtree.header().has_error()
            || !res.subtree.arena.externals.is_empty()
        {
            last_reason = "invalid or nested boundary";
            continue;
        }
        // The parse must consume exactly the edited span.
        let actual_abs_end = TextSize(slice_start as u32 + res.new_end.0);
        if actual_abs_end != TextSize(slice_end as u32) {
            last_reason = "span invariant violated";
            continue;
        }
        // The surrounding parser must resume in the same state.
        if res.exit_state != target.exit_state {
            last_reason = "exit_state invariant violated";
            continue;
        }
        // The block must end the same way, including the indentation level of a dedent.
        if BoundaryTermination::from_end(!body.contains('\n'), res.popped_col) != target.termination
        {
            last_reason = "termination invariant violated";
            continue;
        }
        // Keep a list checkpoint only if its old lookahead still covers
        // the new leaf. Otherwise rebuild that part of the list.
        if let Some(list) = &table.list
            && let Some(through) = list.read_through(target.lex_range.end().0)
            && slice_start as i64 + i64::from(res.read_through.0)
                > i64::from(through) + delta as i64
        {
            last_reason = "boundary lookahead changed";
            continue;
        }

        let skeleton_dirty = res.has_member_write != target.has_member_write;

        let mut updated_entry = target.clone();
        updated_entry.lex_range = TextRange::new(target.lex_range.start(), actual_abs_end);
        let tight_end = ((target.tight_range.end().0 as isize + delta)
            .max(target.tight_range.start().0 as isize) as u32)
            .min(actual_abs_end.0);
        updated_entry.tight_range = TextRange::new(target.tight_range.start(), TextSize(tight_end));
        updated_entry.subtree = res.subtree;
        updated_entry.ast_ids = res.ast_ids;
        Arc::make_mut(&mut updated_entry.ast_ids).boundary = target.id;
        updated_entry.has_member_write = res.has_member_write;
        updated_entry.local_imports = res.local_imports;
        return Tier1Outcome::Applied {
            boundary_id: target.id,
            skeleton_dirty,
            updated_entry,
        };
    }

    Tier1Outcome::Escalate {
        reason: last_reason,
    }
}

impl BoundaryTable {
    /// Reparse a leaf only when the surrounding skeleton can be kept as is.
    /// Both the workspace and syntax-only callers use the same eligibility checks.
    pub fn reparse_leaf(
        &self,
        source: &str,
        edit: &TextEdit,
        parse: impl FnMut(RuleId, &str, &ParseBoundaryState) -> BoundaryReparseResult,
    ) -> Option<BoundaryEntry> {
        let outcome = reparse_tier1(source, self, edit, parse);
        let Tier1Outcome::Applied {
            boundary_id,
            updated_entry,
            skeleton_dirty: false,
        } = outcome
        else {
            return None;
        };
        let old = self.find_by_id(boundary_id)?;
        if updated_entry.subtree.text_len() != updated_entry.lex_range.len()
            || old.subtree.header().kind != updated_entry.subtree.header().kind
            || old.subtree.header().flags != updated_entry.subtree.header().flags
            || edit.range.start() <= old.tight_range.start()
            || edit.range.end() >= old.tight_range.end()
        {
            return None;
        }
        Some(updated_entry)
    }

    /// Apply a validated leaf edit. A same-length edit leaves sibling positions untouched.
    pub fn replace_leaf(&mut self, entry: BoundaryEntry) {
        let start = entry.lex_range.start();
        let first = self
            .entries
            .partition_point(|e| e.lex_range.start() < start);
        let idx = first
            + self.entries[first..]
                .iter()
                .position(|e| e.id == entry.id)
                .expect("known boundary");
        let end = self.entries[idx].lex_range.end();
        let delta = entry.lex_range.end().0 as isize - end.0 as isize;
        if let Some(list) = &mut self.list {
            ListIndex::replace_leaf(list, start.0, end.0, delta);
        }
        self.entries[idx] = entry;
        if delta == 0 {
            return;
        }
        let shift = |p: TextSize| TextSize((p.0 as isize + delta) as u32);
        for (i, e) in self.entries.iter_mut().enumerate() {
            if i == idx {
                continue;
            }
            if e.lex_range.start() >= end {
                e.lex_range = TextRange::new(shift(e.lex_range.start()), shift(e.lex_range.end()));
                e.tight_range =
                    TextRange::new(shift(e.tight_range.start()), shift(e.tight_range.end()));
            } else if e.lex_range.start() <= start && e.lex_range.end() >= end {
                e.lex_range = TextRange::new(e.lex_range.start(), shift(e.lex_range.end()));
                e.tight_range = TextRange::new(e.tight_range.start(), shift(e.tight_range.end()));
            }
        }
    }
}

/// One edit stream retains at most one local-arena digest state. Length changes also
/// change ancestor headers, so their local bytes must be hashed again.
#[derive(Default)]
pub struct LiveDigestCache(Option<(lignin_base::StructuralDigest128, Box<blake3::Hasher>)>);

/// Replaces the old subtree by identity in `live_root.arena.externals` and updates `text_len` on
/// the affected ancestors.
pub fn patch_live_root_external(
    live_root: &mut GreenSubtree,
    old_subtree: &GreenSubtree,
    new_subtree: GreenSubtree,
    cache: &mut LiveDigestCache,
) -> Option<()> {
    let arena = &live_root.arena;
    let ext_pos = arena
        .externals
        .iter()
        .position(|e| Arc::ptr_eq(&e.arena, &old_subtree.arena) && e.node == old_subtree.node)?;
    let old_len = arena.externals[ext_pos].text_len().0;
    let new_len = new_subtree.text_len().0;
    let delta = new_len as isize - old_len as isize;

    let arena = Arc::make_mut(&mut live_root.arena);
    arena.externals[ext_pos] = new_subtree;
    if delta != 0 {
        // Recompute node text_len bottom-up along the nodes containing this external slot
        let target_slot = crate::green::TaggedSlot::external(ext_pos as u32);
        let mut dirty = vec![false; arena.nodes.len()];
        for nid in 0..arena.nodes.len() {
            let slots = arena.node_slots(lignin_base::NodeId(nid as u32));
            let mut hit = false;
            for &s in slots {
                if s == target_slot {
                    hit = true;
                    break;
                }
                if let crate::green::DecodedSlot::LocalNode(c) = s.decode()
                    && dirty[c as usize]
                {
                    hit = true;
                    break;
                }
            }
            if hit {
                dirty[nid] = true;
                arena.nodes[nid].text_len = (arena.nodes[nid].text_len as isize + delta) as u32;
            }
        }
    }

    let state = if delta == 0
        && let Some((previous, state)) = cache.0.take()
        && previous == arena.structural_digest
    {
        state
    } else {
        Box::new(arena.local_digest_state())
    };
    arena.structural_digest = arena.finish_cached_digest((*state).clone());
    cache.0 = Some((arena.structural_digest, state));
    Some(())
}

/// Tier 2 index of boundaries that a new parse can skip.
pub struct Tier2ReuseIndex<T> {
    old_table: T,
    // Only list windows can prove which prefix checkpoints did not read
    // the changed bytes. A file parse can reuse the suffix alone.
    prefix_end: u32,
    edit_old_end: u32,
    delta: isize,
    cursor: usize,
}

impl<T: std::borrow::Borrow<BoundaryTable>> Tier2ReuseIndex<T> {
    pub fn new(old_table: T, edit_old_end: u32, delta: isize) -> Self {
        Self {
            old_table,
            prefix_end: 0,
            edit_old_end,
            delta,
            cursor: 0,
        }
    }

    /// The parser normally visits boundaries in order. A speculative branch
    /// can roll back, in which case seek to the earlier position again.
    fn try_reuse(
        &mut self,
        new_pos: TextSize,
        rule_id: RuleId,
        current_state: &ParseBoundaryState,
    ) -> Option<&BoundaryEntry> {
        let prefix = new_pos.0 < self.prefix_end;
        let old_pos = if prefix {
            new_pos.0
        } else {
            let at = u32::try_from(i64::from(new_pos.0).checked_sub(self.delta as i64)?).ok()?;
            if at < self.edit_old_end {
                return None;
            }
            at
        };
        let entries = &self.old_table.borrow().entries;
        if self.cursor > 0 && entries[self.cursor - 1].lex_range.start().0 >= old_pos {
            self.cursor = entries.partition_point(|e| e.lex_range.start().0 < old_pos);
        }
        while self.cursor < entries.len() && entries[self.cursor].lex_range.start().0 < old_pos {
            self.cursor += 1;
        }
        entries[self.cursor..]
            .iter()
            .take_while(|e| e.lex_range.start().0 == old_pos)
            .find(|e| {
                e.rule_id == rule_id
                    && !e.entry_state.requires_full_parse
                    && !e.exit_state.requires_full_parse
                    && (!prefix || e.lex_range.end().0 <= self.prefix_end)
                    && &e.entry_state == current_state
                    && e.subtree.arena.externals.is_empty()
                    && !e.subtree.header().has_error()
                    && !e.subtree.header().is_incomplete()
            })
    }

    /// Include the old prefix's lexer dependencies when recording a new
    /// list index. Without an old checkpoint, conservatively depend on EOF.
    pub fn skipped_read_through(&self, end: usize, source_len: usize) -> usize {
        let delta = if end <= self.prefix_end as usize {
            0
        } else {
            self.delta
        };
        let past = u32::try_from(end as i64 - delta as i64).ok();
        self.old_table
            .borrow()
            .list
            .as_ref()
            .and_then(|l| l.read_through(past?))
            .and_then(|offset| (offset as usize).checked_add_signed(delta))
            .unwrap_or(source_len)
    }

    /// All hosts must validate the declaration anchor before claiming a
    /// suffix block. A failed match must leave occurrence counts unchanged.
    pub fn try_skip(
        &mut self,
        rt: &mut crate::HostRuntime,
        pos: usize,
        source_len: usize,
        rule_id: RuleId,
        erased_anchor: impl FnOnce(&[crate::FlatEvent]) -> Option<(BoundaryId, u16, Vec<u8>)>,
    ) -> Option<usize> {
        let start = TextSize(u32::try_from(pos).ok()?);
        let entry = self.try_reuse(start, rule_id, &rt.snapshot_boundary_state(start.0))?;
        let end = start.0.checked_add(entry.lex_range.len().0)?;
        if end as usize > source_len || end <= start.0 {
            return None;
        }
        let anchor = erased_anchor(&rt.events)?;
        let occurrence = rt.anchor_counts.get(&anchor).copied().unwrap_or_default();
        if BoundaryId::compute(anchor.0, anchor.1, &anchor.2, occurrence) != entry.id {
            return None;
        }
        rt.anchor_counts.insert(anchor, occurrence + 1);
        rt.clear_scan_cache();
        rt.lex_mode = entry.exit_state.lex_mode.0;
        rt.ctx_mask = entry.exit_state.ctx_mask;
        rt.prev_kind = entry.exit_state.prev_kind;
        rt.layout_metrics.clear();
        rt.layout_metrics
            .extend_from_slice(&entry.exit_state.layout_metrics);
        rt.layout_stack.clear();
        rt.layout_stack
            .extend_from_slice(&entry.exit_state.layout_stack);
        rt.push_reused_boundary(entry.clone(), rule_id, start.0, end);
        Some(end as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::HostRuntime;
    use crate::sink::{TreeSink, TreeSinkConfig};

    fn static_tok(_: u16) -> Option<&'static str> {
        None
    }

    fn make_entry(
        id: u64,
        start: u32,
        end: u32,
        src: &str,
        term: BoundaryTermination,
    ) -> BoundaryEntry {
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0);
        rt.push_token(10, start, end - start, true);
        rt.finish_node();
        let out = TreeSink::build(src, &rt.events, TreeSinkConfig::simple(static_tok));
        BoundaryEntry {
            id: BoundaryId(id),
            rule_id: RuleId(1),
            tight_range: TextRange::new(TextSize(start), TextSize(end)),
            lex_range: TextRange::new(TextSize(start), TextSize(end)),
            termination: term,
            entry_state: ParseBoundaryState::default(),
            exit_state: ParseBoundaryState::default(),
            subtree: out.subtree,
            ast_ids: Arc::new(out.ast_ids),
            has_member_write: false,
            local_imports: Box::new([]),
        }
    }

    #[test]
    fn tier1_applies_and_shifts_subsequent_boundaries() {
        let src = "{aaa}{bbb}";
        let table = BoundaryTable {
            list: None,
            entries: Box::new([
                make_entry(1, 0, 5, src, BoundaryTermination::SingleLineSuite),
                make_entry(2, 5, 10, src, BoundaryTermination::SingleLineSuite),
            ]),
        };
        let edit = TextEdit {
            range: TextRange::new(TextSize(1), TextSize(4)),
            replacement: "aaaaa".into(),
        };
        let new_src = edit.apply(src);
        assert_eq!(new_src, "{aaaaa}{bbb}");

        let outcome = reparse_tier1(&new_src, &table, &edit, |_, suffix, exit| {
            assert_eq!(suffix, "{aaaaa}{bbb}");
            let slice = &suffix[..=suffix.find('}').unwrap()];
            let mut rt = HostRuntime::new();
            rt.start_node(1, false, 0);
            rt.push_token(10, 0, slice.len() as u32, true);
            rt.finish_node();
            let out = TreeSink::build(slice, &rt.events, TreeSinkConfig::simple(static_tok));
            BoundaryReparseResult {
                subtree: out.subtree,
                ast_ids: Arc::new(out.ast_ids),
                new_end: TextSize(slice.len() as u32),
                exit_state: exit.clone(),
                read_through: TextSize(slice.len() as u32),
                popped_col: None,
                has_member_write: false,
                local_imports: Box::new([]),
                diagnostics: Box::new([]),
            }
        });

        match outcome {
            Tier1Outcome::Applied {
                boundary_id,
                skeleton_dirty,
                updated_entry,
            } => {
                let mut updated_table = table;
                updated_table.replace_leaf(updated_entry);
                assert_eq!(boundary_id, BoundaryId(1));
                assert!(!skeleton_dirty);
                assert_eq!(
                    updated_table.entries[0].lex_range,
                    TextRange::new(TextSize(0), TextSize(7))
                );
                assert_eq!(
                    updated_table.entries[1].lex_range,
                    TextRange::new(TextSize(7), TextSize(12))
                );
            }
            Tier1Outcome::Escalate { reason } => panic!("unexpected escalate: {reason}"),
        }
    }

    #[test]
    fn tier1_escalates_on_state_or_popped_col_mismatch() {
        let src = "    pass\n";
        let table = BoundaryTable {
            list: None,
            entries: Box::new([make_entry(
                1,
                0,
                9,
                src,
                BoundaryTermination::LayoutDedent { body_min_col: 4 },
            )]),
        };
        let edit = TextEdit {
            range: TextRange::new(TextSize(4), TextSize(8)),
            replacement: "noop".into(),
        };
        let new_src = edit.apply(src);
        let outcome = reparse_tier1(&new_src, &table, &edit, |_, slice, exit| {
            let mut rt = HostRuntime::new();
            rt.start_node(1, false, 0);
            rt.push_token(10, 0, slice.len() as u32, true);
            rt.finish_node();
            let out = TreeSink::build(slice, &rt.events, TreeSinkConfig::simple(static_tok));
            BoundaryReparseResult {
                subtree: out.subtree,
                ast_ids: Arc::new(out.ast_ids),
                new_end: TextSize(slice.len() as u32),
                exit_state: exit.clone(),
                read_through: TextSize(slice.len() as u32),
                popped_col: Some(2), // mismatched indentation col!
                has_member_write: false,
                local_imports: Box::new([]),
                diagnostics: Box::new([]),
            }
        });
        assert!(matches!(outcome, Tier1Outcome::Escalate { .. }));
    }

    #[test]
    fn parse_local_dependencies_block_standalone_reparse_and_reuse() {
        let src = "{aaa}{bbb}";
        let edit = TextEdit {
            range: TextRange::new(TextSize(6), TextSize(7)),
            replacement: "c".into(),
        };
        for entry_dependency in [true, false] {
            let mut item = make_entry(2, 5, 10, src, BoundaryTermination::ExplicitDelimiter);
            item.entry_state.requires_full_parse = entry_dependency;
            item.exit_state.requires_full_parse = !entry_dependency;
            let table = BoundaryTable {
                list: None,
                entries: Box::new([item]),
            };
            let outcome = reparse_tier1(&edit.apply(src), &table, &edit, |_, _, _| {
                panic!("cannot reconstruct parse-local state in a standalone parse")
            });
            assert!(matches!(outcome, Tier1Outcome::Escalate { .. }));
            let mut reuse = Tier2ReuseIndex::new(&table, 1, 0);
            let current = &table.entries[0].entry_state;
            assert!(reuse.try_reuse(TextSize(5), RuleId(1), current).is_none());
        }
    }

    #[test]
    fn tier2_reuses_untouched_suffix_boundary() {
        let src = "{aaa}{bbb}";
        let table = BoundaryTable {
            list: None,
            entries: Box::new([
                make_entry(1, 0, 5, src, BoundaryTermination::ExplicitDelimiter),
                make_entry(2, 5, 10, src, BoundaryTermination::ExplicitDelimiter),
            ]),
        };
        let edit = TextEdit {
            range: TextRange::new(TextSize(0), TextSize(0)),
            replacement: "fn header() {}".into(),
        };
        let mut reuse = Tier2ReuseIndex::new(&table, edit.range.end().0, edit.delta_bytes());
        let state = ParseBoundaryState::default();
        let reused = reuse.try_reuse(TextSize(5 + 14), RuleId(1), &state);
        assert_eq!(reused.map(|e| e.id), Some(BoundaryId(2)));
        assert!(reuse.try_reuse(TextSize(0), RuleId(1), &state).is_none());
    }
}
