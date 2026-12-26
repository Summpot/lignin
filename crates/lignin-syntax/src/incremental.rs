//! 两级块级增量解析引擎（Tier 1 原位块重解析 + Tier 2 结构化跳块复用，规格 03 §4）

use std::sync::Arc;

use lignin_base::{BoundaryId, EncodedLexState, RuleId, TextRange, TextSize};

use crate::ast_id::{BoundaryEntry, BoundaryTable, BoundaryTermination, LocalAstIdMap, RawImportSpec};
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

/// 单块重解析返回结果
#[derive(Clone, Debug)]
pub struct BoundaryReparseResult {
    pub subtree: GreenSubtree,
    pub ast_ids: Arc<LocalAstIdMap>,
    pub new_end: TextSize,
    pub exit_state: EncodedLexState,
    pub termination: BoundaryTermination,
    pub popped_col_8: Option<u32>,
    pub has_self_attr_write: bool,
    pub local_imports: Box<[RawImportSpec]>,
}

/// Tier 1 原位块重解析结果
#[derive(Clone, Debug)]
pub enum Tier1Outcome {
    /// 三不变量全部通过，仅需更新单个 `BoundaryBlockInput`（`skeleton_dirty == true` 时同步刷新骨架）
    Applied {
        boundary_id: BoundaryId,
        skeleton_dirty: bool,
        updated_table: Arc<BoundaryTable>,
        updated_entry: BoundaryEntry,
    },
    /// 任一不变量失败，升级至外层边界或 Tier 2 结构化跳块重解析
    Escalate {
        reason: &'static str,
    },
}

/// Tier 1：原位块级重解析与三不变量校验（规格 03 §4.1）
pub fn reparse_tier1<F>(
    new_source: &str,
    table: &BoundaryTable,
    edit: &TextEdit,
    mut reparse_fn: F,
) -> Tier1Outcome
where
    F: FnMut(RuleId, &str, &EncodedLexState, BoundaryTermination) -> BoundaryReparseResult,
{
    let Some(target) = table.find_innermost_covering(edit.range) else {
        return Tier1Outcome::Escalate {
            reason: "no covering boundary",
        };
    };
    let delta = edit.delta_bytes();
    let expected_end = (target.lex_range.end().0 as isize + delta) as isize;
    if expected_end < target.lex_range.start().0 as isize
        || expected_end as usize > new_source.len()
    {
        return Tier1Outcome::Escalate {
            reason: "edit shrinks boundary out of bounds",
        };
    }
    let slice_start = target.lex_range.start().0 as usize;
    let slice_end = expected_end as usize;
    let slice = &new_source[slice_start..slice_end];

    let res = reparse_fn(target.rule_id, slice, &target.entry_state, target.termination);

    // 不变量 1：跨度不变量
    let actual_abs_end = TextSize(slice_start as u32 + res.new_end.0);
    if actual_abs_end != TextSize(slice_end as u32) {
        return Tier1Outcome::Escalate {
            reason: "span invariant violated",
        };
    }
    // 不变量 2：词法/Filter 退出状态不变量
    if res.exit_state != target.exit_state {
        return Tier1Outcome::Escalate {
            reason: "exit_state invariant violated",
        };
    }
    // 不变量 3：终结形态与缩进列不变量
    if res.termination != target.termination {
        return Tier1Outcome::Escalate {
            reason: "termination invariant violated",
        };
    }
    if let BoundaryTermination::LayoutDedent { body_min_col_8, .. } = target.termination
        && res.popped_col_8 != Some(body_min_col_8)
    {
        return Tier1Outcome::Escalate {
            reason: "layout popped_col_8 invariant violated",
        };
    }

    let skeleton_dirty = res.has_self_attr_write != target.has_self_attr_write
        || res.local_imports != target.local_imports;

    let mut updated_entries = Vec::with_capacity(table.entries.len());
    let mut updated_entry = target.clone();
    for entry in table.entries.iter() {
        if entry.id == target.id {
            let mut next = entry.clone();
            next.lex_range = TextRange::new(entry.lex_range.start(), actual_abs_end);
            next.tight_range = next.lex_range;
            next.subtree = res.subtree.clone();
            next.ast_ids = res.ast_ids.clone();
            next.has_self_attr_write = res.has_self_attr_write;
            next.local_imports = res.local_imports.clone();
            updated_entry = next.clone();
            updated_entries.push(next);
        } else if entry.lex_range.start().0 >= target.lex_range.end().0 {
            let mut next = entry.clone();
            let s = (entry.lex_range.start().0 as isize + delta) as u32;
            let e = (entry.lex_range.end().0 as isize + delta) as u32;
            next.lex_range = TextRange::new(TextSize(s), TextSize(e));
            let ts = (entry.tight_range.start().0 as isize + delta) as u32;
            let te = (entry.tight_range.end().0 as isize + delta) as u32;
            next.tight_range = TextRange::new(TextSize(ts), TextSize(te));
            updated_entries.push(next);
        } else {
            updated_entries.push(entry.clone());
        }
    }

    Tier1Outcome::Applied {
        boundary_id: target.id,
        skeleton_dirty,
        updated_table: Arc::new(BoundaryTable {
            entries: updated_entries.into_boxed_slice(),
        }),
        updated_entry,
    }
}

/// Tier 2：结构化跳块复用索引（规格 03 §4.2）
pub struct Tier2ReuseIndex<'a> {
    old_table: &'a BoundaryTable,
    edit_old_end: u32,
    delta: isize,
}

impl<'a> Tier2ReuseIndex<'a> {
    pub fn new(old_table: &'a BoundaryTable, edit: &TextEdit) -> Self {
        Self {
            old_table,
            edit_old_end: edit.range.end().0,
            delta: edit.delta_bytes(),
        }
    }

    /// 在新源码偏移 `new_pos` 处尝试 O(1)/O(log B) 复用未改动后缀中的既有 `@boundary`
    pub fn try_reuse(
        &self,
        new_pos: TextSize,
        rule_id: RuleId,
        current_state: &EncodedLexState,
    ) -> Option<&'a BoundaryEntry> {
        let old_pos_signed = new_pos.0 as isize - self.delta;
        if old_pos_signed < self.edit_old_end as isize {
            return None;
        }
        let old_pos = old_pos_signed as u32;
        let idx = self
            .old_table
            .entries
            .partition_point(|e| e.lex_range.start().0 < old_pos);
        for entry in &self.old_table.entries[idx..] {
            if entry.lex_range.start().0 != old_pos {
                break;
            }
            if entry.rule_id == rule_id && &entry.entry_state == current_state {
                return Some(entry);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::HostRuntime;
    use crate::sink::{TreeSink, TreeSinkConfig};
    use smallvec::smallvec;

    fn static_tok(_: u16) -> Option<&'static str> {
        None
    }

    fn make_entry(id: u64, start: u32, end: u32, src: &str, term: BoundaryTermination) -> BoundaryEntry {
        let mut rt = HostRuntime::new(0, 0);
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
            entry_state: EncodedLexState(smallvec![0]),
            exit_state: EncodedLexState(smallvec![0]),
            subtree: out.subtree,
            ast_ids: Arc::new(out.ast_ids),
            has_self_attr_write: false,
            local_imports: Box::new([]),
        }
    }

    #[test]
    fn tier1_applies_and_shifts_subsequent_boundaries() {
        let src = "{aaa}{bbb}";
        let table = BoundaryTable {
            entries: Box::new([
                make_entry(1, 0, 5, src, BoundaryTermination::ExplicitDelimiter),
                make_entry(2, 5, 10, src, BoundaryTermination::ExplicitDelimiter),
            ]),
        };
        let edit = TextEdit {
            range: TextRange::new(TextSize(1), TextSize(4)),
            replacement: "aaaaa".into(),
        };
        let new_src = edit.apply(src);
        assert_eq!(new_src, "{aaaaa}{bbb}");

        let outcome = reparse_tier1(&new_src, &table, &edit, |_, slice, exit, term| {
            let mut rt = HostRuntime::new(0, 0);
            rt.start_node(1, false, 0);
            rt.push_token(10, 0, slice.len() as u32, true);
            rt.finish_node();
            let out = TreeSink::build(slice, &rt.events, TreeSinkConfig::simple(static_tok));
            BoundaryReparseResult {
                subtree: out.subtree,
                ast_ids: Arc::new(out.ast_ids),
                new_end: TextSize(slice.len() as u32),
                exit_state: exit.clone(),
                termination: term,
                popped_col_8: None,
                has_self_attr_write: false,
                local_imports: Box::new([]),
            }
        });

        match outcome {
            Tier1Outcome::Applied {
                boundary_id,
                skeleton_dirty,
                updated_table,
                ..
            } => {
                assert_eq!(boundary_id, BoundaryId(1));
                assert!(!skeleton_dirty);
                assert_eq!(updated_table.entries[0].lex_range, TextRange::new(TextSize(0), TextSize(7)));
                assert_eq!(updated_table.entries[1].lex_range, TextRange::new(TextSize(7), TextSize(12)));
            }
            Tier1Outcome::Escalate { reason } => panic!("unexpected escalate: {reason}"),
        }
    }

    #[test]
    fn tier1_escalates_on_state_or_popped_col_mismatch() {
        let src = "    pass\n";
        let table = BoundaryTable {
            entries: Box::new([make_entry(
                1,
                0,
                9,
                src,
                BoundaryTermination::LayoutDedent {
                    parent_col_8: 0,
                    body_min_col_8: 4,
                },
            )]),
        };
        let edit = TextEdit {
            range: TextRange::new(TextSize(4), TextSize(8)),
            replacement: "noop".into(),
        };
        let new_src = edit.apply(src);
        let outcome = reparse_tier1(&new_src, &table, &edit, |_, slice, exit, term| {
            let mut rt = HostRuntime::new(0, 0);
            rt.start_node(1, false, 0);
            rt.push_token(10, 0, slice.len() as u32, true);
            rt.finish_node();
            let out = TreeSink::build(slice, &rt.events, TreeSinkConfig::simple(static_tok));
            BoundaryReparseResult {
                subtree: out.subtree,
                ast_ids: Arc::new(out.ast_ids),
                new_end: TextSize(slice.len() as u32),
                exit_state: exit.clone(),
                termination: term,
                popped_col_8: Some(2), // mismatched indentation col!
                has_self_attr_write: false,
                local_imports: Box::new([]),
            }
        });
        assert!(matches!(outcome, Tier1Outcome::Escalate { .. }));
    }

    #[test]
    fn tier2_reuses_untouched_suffix_boundary() {
        let src = "{aaa}{bbb}";
        let table = BoundaryTable {
            entries: Box::new([
                make_entry(1, 0, 5, src, BoundaryTermination::ExplicitDelimiter),
                make_entry(2, 5, 10, src, BoundaryTermination::ExplicitDelimiter),
            ]),
        };
        let edit = TextEdit {
            range: TextRange::new(TextSize(0), TextSize(0)),
            replacement: "fn header() {}".into(),
        };
        let reuse = Tier2ReuseIndex::new(&table, &edit);
        let state = EncodedLexState(smallvec![0]);
        let reused = reuse.try_reuse(TextSize(5 + 14), RuleId(1), &state);
        assert_eq!(reused.map(|e| e.id), Some(BoundaryId(2)));
        assert!(reuse.try_reuse(TextSize(0), RuleId(1), &state).is_none());
    }
}
