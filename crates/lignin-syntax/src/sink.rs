//! Builds a compact `GreenArena`, `LocalAstIdMap` and `StructuralDigest128` in one pass over
//! `FlatEvent` values.
//!
//! The sink follows Pratt `forward_parent` links, attaches trivia at either virtual token anchor
//! and splits trailing comments across nested dedents. It propagates `HAS_ERROR`, `IS_INCOMPLETE`
//! and `ctx_hazard_mask` from children to parents.

use std::sync::Arc;

use lignin_base::{BoundaryId, NodeId, RuleId};

use crate::abi::{BoundaryEventMeta, EventTag, FlatEvent};
use crate::ast_id::{
    BoundaryEntry, BoundaryTable, BoundaryTermination, LocalAstIdMap, ParseBoundaryState,
};
use crate::green::{
    BoundaryStubData, GreenArena, GreenSubtree, NodeFlags, NodeHeader, TaggedSlot, TokenData,
    TokenFlags, TriviaData, TriviaKind, compute_structural_digest,
};

const BOGUS_NODE: u16 = 0x0FFE;

pub type StaticTokenTextFn = fn(u16) -> Option<&'static str>;
pub type ValidateLhsFn = fn(node_kind: u16, field_slot: usize, child_kind: u16) -> bool;

#[derive(Clone, Copy, Debug)]
pub struct TreeSinkConfig<'a> {
    pub boundary_id: BoundaryId,
    pub static_token_text: StaticTokenTextFn,
    /// Sorted node kinds with an intrinsic context mask or delimiter reset.
    pub contexts: &'a [(u16, u8, bool)],
    /// A false result from the `@validate-lhs` check emits a diagnostic when the node closes.
    pub validate_lhs: Option<ValidateLhsFn>,
    /// Split at a list item boundary once token text reaches this limit (default 8 MiB).
    pub max_token_text_bytes: usize,
    /// Also split when the number of trivia entries reaches this limit (8,388,608 by default).
    pub max_trivia_count: usize,
}

impl<'a> TreeSinkConfig<'a> {
    pub fn with_contexts(mut self, contexts: &'a [(u16, u8, bool)]) -> Self {
        self.contexts = contexts;
        self
    }

    pub fn simple(static_token_text: StaticTokenTextFn) -> Self {
        Self {
            boundary_id: BoundaryId::ROOT,
            static_token_text,
            contexts: &[],
            validate_lhs: None,
            max_token_text_bytes: 8 * 1024 * 1024,
            max_trivia_count: 8 * 1024 * 1024,
        }
    }
}

pub struct TreeSinkOutput {
    pub subtree: GreenSubtree,
    pub ast_ids: LocalAstIdMap,
    pub diagnostics: Vec<lignin_base::Diagnostic>,
}

pub struct DualViewOutput {
    pub live_root: GreenSubtree,
    pub erased_skeleton: GreenSubtree,
    pub skeleton_ast_ids: Arc<LocalAstIdMap>,
    pub boundaries: Arc<BoundaryTable>,
    pub diagnostics: Vec<lignin_base::Diagnostic>,
}

#[derive(Clone, Copy, Debug)]
struct PendingTrivia {
    kind: TriviaKind,
    offset: u32,
    len: u32,
}

#[derive(Clone, Copy, Debug)]
struct PendingVirtual {
    kind: u16,
    before_trivia: bool,
    threshold_col: u32,
    metric: u8,
}

struct OpenFrame {
    kind: u16,
    low_flags: u8,
    ctx_hazard: u8,
    text_len: u32,
    slots_start: usize,
}

pub struct TreeSink<'a> {
    source: &'a str,
    cfg: TreeSinkConfig<'a>,
    nodes: Vec<NodeHeader>,
    slots: Vec<TaggedSlot>,
    tokens: Vec<TokenData>,
    trivia: Vec<TriviaData>,
    token_text: String,
    trivia_text: String,
    externals: Vec<GreenSubtree>,
    boundary_stubs: Vec<BoundaryStubData>,
    frames: Vec<OpenFrame>,
    frame_slots: Vec<TaggedSlot>,
    pending_trivia: Vec<PendingTrivia>,
    pending_virtuals: Vec<PendingVirtual>,
    virtual_lengths: Vec<(u32, u32)>,
    tmp_trivia: Vec<PendingTrivia>,
    tmp_virtuals: Vec<PendingVirtual>,
    tmp_line_groups: Vec<TriviaLineGroup>,
    /// Closed nodes ending at the last real token. Trailing trivia still contributes to each
    /// node's `text_len`.
    last_closed_tail_nodes: Vec<NodeId>,
    // Innermost still-open frame containing the last real token. New
    // siblings may already be open when its trailing newline is assigned.
    last_token_depth: usize,
    /// External subtrees and boundary stubs block trivia from attaching to earlier tokens.
    last_emitted_was_external: bool,
    /// Diagnostics emitted while closing nodes, including `@validate-lhs` errors.
    sink_diagnostics: Vec<lignin_base::Diagnostic>,
}

impl<'a> TreeSink<'a> {
    pub fn build(source: &'a str, events: &[FlatEvent], cfg: TreeSinkConfig<'a>) -> TreeSinkOutput {
        let (subtree, diagnostics) =
            Self::build_subtree_with_diags(source, events, &[], cfg, Vec::new());
        let ast_ids = LocalAstIdMap::build(cfg.boundary_id, &subtree);
        TreeSinkOutput {
            subtree,
            ast_ids,
            diagnostics,
        }
    }

    pub fn build_subtree_only(
        source: &'a str,
        events: &[FlatEvent],
        prebuilt_externals: &[GreenSubtree],
        cfg: TreeSinkConfig<'a>,
    ) -> GreenSubtree {
        Self::build_subtree_with_diags(source, events, prebuilt_externals, cfg, Vec::new()).0
    }

    fn build_subtree_with_diags(
        source: &'a str,
        events: &[FlatEvent],
        prebuilt_externals: &[GreenSubtree],
        cfg: TreeSinkConfig<'a>,
        initial_trivia: Vec<PendingTrivia>,
    ) -> (GreenSubtree, Vec<lignin_base::Diagnostic>) {
        let est_text = (events.len().saturating_mul(2) + 16).min(source.len().saturating_add(16));
        let mut sink = Self {
            source,
            cfg,
            nodes: Vec::with_capacity(events.len() / 4 + 4),
            slots: Vec::with_capacity(events.len() / 2 + 4),
            tokens: Vec::with_capacity(events.len() / 4 + 4),
            trivia: Vec::with_capacity(events.len() / 4 + 4),
            token_text: String::with_capacity(est_text / 2 + 8),
            trivia_text: String::with_capacity(est_text / 2 + 8),
            externals: Vec::new(),
            boundary_stubs: Vec::new(),
            frames: Vec::with_capacity(32),
            frame_slots: Vec::with_capacity(64),
            pending_trivia: initial_trivia,
            pending_virtuals: Vec::new(),
            virtual_lengths: Vec::new(),
            tmp_trivia: Vec::with_capacity(8),
            tmp_virtuals: Vec::with_capacity(4),
            tmp_line_groups: Vec::with_capacity(4),
            last_closed_tail_nodes: Vec::with_capacity(8),
            last_token_depth: 0,
            last_emitted_was_external: false,
            sink_diagnostics: Vec::new(),
        };

        // Allocate the consumed-event bitmap only for forward links from Pratt `Precede`.
        let has_forward = events
            .iter()
            .any(|e| e.tag() == EventTag::Start && e.payload_a != 0);
        let mut forward_parents = Vec::new();
        let mut consumed_forward = if has_forward {
            vec![false; events.len()]
        } else {
            Vec::new()
        };
        let mut i = 0;
        let n = events.len();
        while i < n {
            if has_forward && consumed_forward[i] {
                i += 1;
                continue;
            }
            let ev = events[i];
            match ev.tag() {
                EventTag::Start => {
                    // At either arena limit, put the next list item in a child arena.
                    if ev.payload_a == 0
                        && (sink.token_text.len() >= sink.cfg.max_token_text_bytes
                            || sink.trivia.len() >= sink.cfg.max_trivia_count)
                        && sink
                            .frames
                            .last()
                            .is_some_and(|f| (f.low_flags & (NodeFlags::IS_LIST as u8)) != 0)
                    {
                        let mut depth = 1usize;
                        let mut j = i + 1;
                        while j < n && depth > 0 {
                            match events[j].tag() {
                                EventTag::Start => depth += 1,
                                EventTag::Finish => depth -= 1,
                                _ => {}
                            }
                            if depth > 0 {
                                j += 1;
                            }
                        }
                        if depth == 0 && j < n {
                            if !sink.pending_virtuals.is_empty() {
                                sink.flush_trailing_at_eof();
                            }
                            let child_triv = core::mem::take(&mut sink.pending_trivia);
                            let (ext_sub, ext_diags) = Self::build_subtree_with_diags(
                                source,
                                &events[i..=j],
                                prebuilt_externals,
                                cfg,
                                child_triv,
                            );
                            sink.sink_diagnostics.extend(ext_diags);
                            let ext_idx = sink.externals.len() as u32;
                            let ext_len = ext_sub.text_len().0;
                            let ext_hdr = ext_sub.header();
                            sink.externals.push(ext_sub);
                            sink.last_closed_tail_nodes.clear();
                            sink.last_token_depth = 0;
                            sink.last_emitted_was_external = true;
                            if let Some(f) = sink.frames.last_mut() {
                                sink.frame_slots.push(TaggedSlot::external(ext_idx));
                                f.text_len += ext_len;
                                f.low_flags |= (ext_hdr.flags as u8)
                                    & (NodeFlags::HAS_ERROR | NodeFlags::IS_INCOMPLETE) as u8;
                                f.ctx_hazard |= ext_hdr.ctx_hazard_mask();
                            }
                            i = j + 1;
                            continue;
                        }
                    }
                    if has_forward && ev.payload_a != 0 {
                        forward_parents.clear();
                        let mut cur = i;
                        loop {
                            if cur != i {
                                consumed_forward[cur] = true;
                            }
                            forward_parents.push(events[cur]);
                            let jump = events[cur].payload_a as usize;
                            if jump == 0 {
                                break;
                            }
                            cur += jump;
                            if cur >= n {
                                break;
                            }
                        }
                        // Open the outermost ancestor first.
                        for &ancestor in forward_parents.iter().rev() {
                            sink.open_node(ancestor);
                        }
                    } else {
                        sink.open_node(ev);
                    }
                }
                EventTag::Finish => {
                    if sink.frames.len() == 1
                        && (!sink.pending_virtuals.is_empty() || !sink.pending_trivia.is_empty())
                    {
                        sink.flush_trailing_at_eof();
                    }
                    sink.finish_node();
                }
                EventTag::Trivia => {
                    sink.pending_trivia.push(PendingTrivia {
                        kind: TriviaKind::from_u8(ev.kind() as u8),
                        offset: ev.payload_a,
                        len: ev.payload_b,
                    });
                }
                EventTag::VirtualAtToken | EventTag::VirtualBeforeTrivia => {
                    // This frame owns the slot. Only trivia waits for the next real token.
                    if !sink.frames.is_empty() {
                        let idx = (sink.tokens.len() + sink.pending_virtuals.len()) as u32;
                        sink.frame_slots.push(TaggedSlot::local_token(idx));
                    }
                    sink.last_closed_tail_nodes.clear();
                    sink.last_token_depth = 0;
                    sink.pending_virtuals.push(PendingVirtual {
                        kind: ev.kind() as u16,
                        before_trivia: ev.tag() == EventTag::VirtualBeforeTrivia,
                        threshold_col: ev.payload_b,
                        metric: ev.payload_a as u8,
                    });
                }
                EventTag::Token => {
                    sink.flush_token(
                        ev.kind() as u16,
                        ev.payload_a,
                        ev.payload_b,
                        ev.has_dynamic_text(),
                    );
                }
                EventTag::Missing => {
                    if let Some(f) = sink.frames.last_mut() {
                        sink.frame_slots.push(TaggedSlot::missing_required());
                        f.low_flags |= (NodeFlags::HAS_ERROR | NodeFlags::IS_INCOMPLETE) as u8;
                    }
                }
                EventTag::Empty => {
                    if sink.frames.last().is_some() {
                        sink.frame_slots.push(TaggedSlot::empty());
                    }
                }
                EventTag::Bogus => {
                    let offset = ev.payload_a;
                    let len = ev.payload_b;
                    let slots_start = sink.frame_slots.len();
                    sink.frames.push(OpenFrame {
                        kind: BOGUS_NODE,
                        low_flags: 0,
                        ctx_hazard: 0,
                        text_len: 0,
                        slots_start,
                    });
                    if len > 0 {
                        sink.flush_token(0x0FFD, offset, len, true);
                    }
                    sink.finish_node();
                }
                EventTag::BoundaryEnter => {
                    // Any pending trivia and virtuals still precede the external.
                    if !sink.pending_trivia.is_empty() || !sink.pending_virtuals.is_empty() {
                        sink.flush_trailing_at_eof();
                    }
                    sink.last_closed_tail_nodes.clear();
                    sink.last_token_depth = 0;
                    if ev.extra == u32::MAX {
                        if let Some(ext) = prebuilt_externals.get(ev.payload_a as usize) {
                            let ext_idx = sink.externals.len() as u32;
                            let ext_len = ext.text_len().0;
                            let ext_hdr = ext.header();
                            sink.externals.push(ext.clone());
                            sink.last_emitted_was_external = true;
                            if let Some(f) = sink.frames.last_mut() {
                                sink.frame_slots.push(TaggedSlot::external(ext_idx));
                                f.text_len += ext_len;
                                f.low_flags |= (ext_hdr.flags as u8)
                                    & (NodeFlags::HAS_ERROR | NodeFlags::IS_INCOMPLETE) as u8;
                                f.ctx_hazard |= ext_hdr.ctx_hazard_mask();
                            }
                        }
                    } else {
                        let bid = ((ev.extra as u64) << 32) | (ev.payload_a as u64);
                        sink.boundary_stubs.push(BoundaryStubData {
                            boundary_id: BoundaryId(bid),
                            rule_id: RuleId(ev.payload_b as u16),
                        });
                        let stub_idx = (sink.boundary_stubs.len() - 1) as u32;
                        sink.last_emitted_was_external = true;
                        if sink.frames.last().is_some() {
                            sink.frame_slots.push(TaggedSlot::boundary_stub(stub_idx));
                        }
                    }
                }
                EventTag::BoundaryExit | EventTag::Tombstone => {}
            }
            i += 1;
        }

        // Attach remaining whitespace and comments to the previous token as trailing trivia.
        if !sink.pending_virtuals.is_empty() || !sink.pending_trivia.is_empty() {
            sink.flush_trailing_at_eof();
        }

        // Close any frames left open by error recovery.
        while sink.frames.len() > 1 {
            sink.finish_node();
        }
        let root_node = if sink.frames.is_empty() {
            if sink.nodes.is_empty() {
                // Even an empty file needs a root.
                sink.nodes.push(NodeHeader::new(0, 0, 0, 0, 0));
            }
            NodeId((sink.nodes.len() - 1) as u32)
        } else {
            sink.finish_node()
        };

        if !sink.virtual_lengths.is_empty() {
            // A DEDENT with comments can arrive after its frame closes. Recompute lengths in
            // green tree postorder to include the comments at every level.
            let mut deltas = vec![0u32; sink.nodes.len()];
            let mut token_bytes = vec![0u32; sink.tokens.len()];
            for (token, len) in sink.virtual_lengths {
                token_bytes[token as usize] += len;
            }
            let mut start = 0;
            for (i, node) in sink.nodes.iter_mut().enumerate() {
                let end = node.slots_end as usize;
                deltas[i] = sink.slots[start..end]
                    .iter()
                    .map(|slot| match slot.decode() {
                        crate::green::DecodedSlot::LocalToken(t) => token_bytes[t as usize],
                        crate::green::DecodedSlot::LocalNode(n) => deltas[n as usize],
                        _ => 0,
                    })
                    .sum();
                node.text_len += deltas[i];
                start = end;
            }
        }
        let digest = compute_structural_digest(
            &sink.nodes,
            &sink.slots,
            &sink.tokens,
            &sink.trivia,
            &sink.token_text,
            &sink.trivia_text,
            &sink.externals,
            &sink.boundary_stubs,
        );
        let arena = Arc::new(GreenArena {
            structural_digest: digest,
            nodes: sink.nodes.into_boxed_slice(),
            slots: sink.slots.into_boxed_slice(),
            tokens: sink.tokens.into_boxed_slice(),
            trivia: sink.trivia.into_boxed_slice(),
            token_text: sink.token_text.into_boxed_str(),
            trivia_text: sink.trivia_text.into_boxed_str(),
            externals: sink.externals.into_boxed_slice(),
            boundary_stubs: sink.boundary_stubs.into_boxed_slice(),
        });
        (
            GreenSubtree {
                arena,
                node: root_node,
            },
            sink.sink_diagnostics,
        )
    }

    /// Recursively splits the event stream into a live tree and an erased skeleton.
    ///
    /// - For `erased` boundaries, the live tree shares the parsed child through
    ///   `TaggedSlot::External`. The skeleton stores a `BoundaryStub`. Nested erased boundaries
    ///   get their own entries.
    /// - Both views keep the skeleton of an `interface-container` while the erased view replaces
    ///   method bodies inside it with stubs.
    #[allow(clippy::too_many_arguments)]
    fn split_dual_view_events(
        source: &'a str,
        events: &[FlatEvent],
        boundary_metas: &[BoundaryEventMeta],
        reused_boundaries: &[BoundaryEntry],
        cfg: TreeSinkConfig<'a>,
        live_events: &mut Vec<FlatEvent>,
        erased_events: &mut Vec<FlatEvent>,
        entries: &mut Vec<BoundaryEntry>,
        prebuilt_externals: &mut Vec<GreenSubtree>,
        diags: &mut Vec<lignin_base::Diagnostic>,
    ) {
        let has_forward = events
            .iter()
            .any(|e| e.tag() == EventTag::Start && e.payload_a != 0);
        let mut old_to_live = if has_forward {
            vec![usize::MAX; events.len()]
        } else {
            Vec::new()
        };
        let mut old_to_erased = if has_forward {
            vec![usize::MAX; events.len()]
        } else {
            Vec::new()
        };
        let mut i = 0usize;
        while i < events.len() {
            let ev = events[i];
            if ev.tag() == EventTag::BoundaryEnter {
                let meta_idx = ev.payload_a as usize;
                let meta_owned =
                    boundary_metas
                        .get(meta_idx)
                        .cloned()
                        .unwrap_or_else(|| BoundaryEventMeta {
                            first_event: i + 1,
                            boundary_id: BoundaryId(ev.payload_a as u64),
                            rule_id: RuleId(ev.payload_b as u16),
                            is_erased: ev.kind() != 0,
                            has_member_write: false,
                            is_single_line: false,
                            start_pos: 0,
                            end_pos: 0,
                            entry_state: ParseBoundaryState::default(),
                            exit_state: ParseBoundaryState::default(),
                            popped_col: None,
                            local_imports: Box::new([]),
                            reused_idx: u32::MAX,
                        });
                let meta = &meta_owned;
                let mut depth = 1usize;
                let mut j = i + 1;
                while j < events.len() && depth > 0 {
                    match events[j].tag() {
                        EventTag::BoundaryEnter => depth += 1,
                        EventTag::BoundaryExit => depth -= 1,
                        _ => {}
                    }
                    if depth > 0 {
                        j += 1;
                    }
                }
                let inner_slice = &events[i + 1..j.min(events.len())];
                if meta.reused_idx != u32::MAX
                    && let Some(reused) = reused_boundaries.get(meta.reused_idx as usize)
                {
                    let lex_range = lignin_base::TextRange::new(
                        lignin_base::TextSize(meta.start_pos),
                        lignin_base::TextSize(meta.end_pos),
                    );
                    let tight_delta_start = reused
                        .tight_range
                        .start()
                        .0
                        .saturating_sub(reused.lex_range.start().0);
                    let tight_len = reused.tight_range.len().0;
                    let tight_start = meta
                        .start_pos
                        .saturating_add(tight_delta_start)
                        .min(meta.end_pos);
                    let tight_end = tight_start.saturating_add(tight_len).min(meta.end_pos);
                    let mut entry = reused.clone();
                    entry.lex_range = lex_range;
                    entry.tight_range = lignin_base::TextRange::new(
                        lignin_base::TextSize(tight_start),
                        lignin_base::TextSize(tight_end),
                    );
                    let ext_idx = prebuilt_externals.len() as u32;
                    prebuilt_externals.push(entry.subtree.clone());
                    entries.push(entry);
                    live_events.push(FlatEvent::new(
                        EventTag::BoundaryEnter,
                        1,
                        ext_idx,
                        meta.rule_id.0 as u32,
                        u32::MAX,
                    ));
                    erased_events.push(FlatEvent::new(
                        EventTag::BoundaryEnter,
                        1,
                        meta.boundary_id.0 as u32,
                        meta.rule_id.0 as u32,
                        (meta.boundary_id.0 >> 32) as u32,
                    ));
                    i = if j < events.len() {
                        j + 1
                    } else {
                        events.len()
                    };
                    continue;
                }
                if meta.is_erased {
                    let mut child_cfg = cfg;
                    child_cfg.boundary_id = meta.boundary_id;
                    // Recursively split nested boundaries inside an erased boundary if present
                    let has_nested = inner_slice
                        .iter()
                        .any(|e| e.tag() == EventTag::BoundaryEnter);
                    let nested_start = entries.len();
                    let (child_subtree, child_ast_ids) = if has_nested {
                        let mut sub_live = Vec::with_capacity(inner_slice.len());
                        let mut sub_erased = Vec::with_capacity(inner_slice.len());
                        let mut sub_exts = Vec::new();
                        Self::split_dual_view_events(
                            source,
                            inner_slice,
                            boundary_metas,
                            reused_boundaries,
                            child_cfg,
                            &mut sub_live,
                            &mut sub_erased,
                            entries,
                            &mut sub_exts,
                            diags,
                        );
                        let (sub_tree, sub_diags) = Self::build_subtree_with_diags(
                            source,
                            &sub_live,
                            &sub_exts,
                            child_cfg,
                            Vec::new(),
                        );
                        diags.extend(sub_diags);
                        let ids = LocalAstIdMap::build(meta.boundary_id, &sub_tree);
                        (sub_tree, ids)
                    } else {
                        let child_out = Self::build(source, inner_slice, child_cfg);
                        diags.extend(child_out.diagnostics);
                        (child_out.subtree, child_out.ast_ids)
                    };

                    // Compute lex_range (exact parser cursor range) and tight_range (first..last real token)
                    let mut tok_min = u32::MAX;
                    let mut tok_max = 0u32;
                    let mut triv_min = u32::MAX;
                    let mut triv_max = 0u32;
                    for ie in inner_slice {
                        match ie.tag() {
                            EventTag::Token => {
                                tok_min = tok_min.min(ie.payload_a);
                                tok_max = tok_max.max(ie.payload_a + ie.payload_b);
                            }
                            EventTag::Trivia => {
                                triv_min = triv_min.min(ie.payload_a);
                                triv_max = triv_max.max(ie.payload_a + ie.payload_b);
                            }
                            _ => {}
                        }
                    }
                    // A reused child has boundary events but no token events.
                    // Its first/last real token still count toward this body.
                    for child in &entries[nested_start..] {
                        if child.subtree.arena.tokens.iter().any(|t| !t.is_virtual()) {
                            tok_min = tok_min.min(child.tight_range.start().0);
                            tok_max = tok_max.max(child.tight_range.end().0);
                        }
                    }
                    let lex_range = if meta.end_pos >= meta.start_pos && meta.end_pos > 0 {
                        lignin_base::TextRange::new(
                            lignin_base::TextSize(meta.start_pos),
                            lignin_base::TextSize(meta.end_pos),
                        )
                    } else {
                        let min_off = tok_min.min(triv_min);
                        let max_end = tok_max.max(triv_max);
                        if min_off == u32::MAX {
                            lignin_base::TextRange::empty(lignin_base::TextSize(0))
                        } else {
                            lignin_base::TextRange::new(
                                lignin_base::TextSize(min_off),
                                lignin_base::TextSize(max_end),
                            )
                        }
                    };
                    let tight_range = if tok_min != u32::MAX && tok_max >= tok_min {
                        lignin_base::TextRange::new(
                            lignin_base::TextSize(tok_min),
                            lignin_base::TextSize(tok_max),
                        )
                    } else {
                        lex_range
                    };
                    let termination =
                        BoundaryTermination::from_end(meta.is_single_line, meta.popped_col);

                    let ext_idx = prebuilt_externals.len() as u32;
                    prebuilt_externals.push(child_subtree.clone());

                    entries.push(BoundaryEntry {
                        id: meta.boundary_id,
                        rule_id: meta.rule_id,
                        tight_range,
                        lex_range,
                        termination,
                        entry_state: meta.entry_state.clone(),
                        exit_state: meta.exit_state.clone(),
                        subtree: child_subtree,
                        ast_ids: Arc::new(child_ast_ids),
                        has_member_write: meta.has_member_write,
                        local_imports: meta.local_imports.clone(),
                    });
                    // Share the child subtree in the live root through an external slot.
                    // and emit erased BoundaryStub in skeleton
                    live_events.push(FlatEvent::new(
                        EventTag::BoundaryEnter,
                        1,
                        ext_idx,
                        meta.rule_id.0 as u32,
                        u32::MAX,
                    ));
                    erased_events.push(FlatEvent::new(
                        EventTag::BoundaryEnter,
                        1,
                        meta.boundary_id.0 as u32,
                        meta.rule_id.0 as u32,
                        (meta.boundary_id.0 >> 32) as u32,
                    ));
                    i = if j < events.len() {
                        j + 1
                    } else {
                        events.len()
                    };
                    continue;
                } else {
                    // interface-container stays visible in skeleton; recurse so inner erased bodies become BoundaryStubs
                    Self::split_dual_view_events(
                        source,
                        inner_slice,
                        boundary_metas,
                        reused_boundaries,
                        cfg,
                        live_events,
                        erased_events,
                        entries,
                        prebuilt_externals,
                        diags,
                    );
                    i = if j < events.len() {
                        j + 1
                    } else {
                        events.len()
                    };
                    continue;
                }
            }
            if has_forward {
                old_to_live[i] = live_events.len();
                old_to_erased[i] = erased_events.len();
            }
            live_events.push(ev);
            erased_events.push(ev);
            i += 1;
        }
        if has_forward {
            for (old_i, ev) in events.iter().enumerate() {
                if ev.tag() == EventTag::Start && ev.payload_a != 0 {
                    let target_old = old_i + ev.payload_a as usize;
                    let src_live = old_to_live[old_i];
                    if src_live != usize::MAX
                        && let Some(&dst_live) = old_to_live.get(target_old)
                        && dst_live != usize::MAX
                        && dst_live >= src_live
                    {
                        live_events[src_live].payload_a = (dst_live - src_live) as u32;
                    }
                    let src_er = old_to_erased[old_i];
                    if src_er != usize::MAX
                        && let Some(&dst_er) = old_to_erased.get(target_old)
                        && dst_er != usize::MAX
                        && dst_er >= src_er
                    {
                        erased_events[src_er].payload_a = (dst_er - src_er) as u32;
                    }
                }
            }
        }
    }

    /// Reuse the live token and slot order when erased children carry no propagated
    /// flags. Overflow fragments and error recovery use the event sink directly.
    fn erase_body_slots(
        live: &GreenSubtree,
        events: &[FlatEvent],
        externals: &[GreenSubtree],
    ) -> Option<GreenSubtree> {
        use crate::green::DecodedSlot;
        let arena = &live.arena;
        if !arena.boundary_stubs.is_empty() || arena.externals.len() != externals.len() {
            return None;
        }
        if externals.is_empty() {
            return Some(live.clone());
        }
        if arena
            .externals
            .iter()
            .zip(externals)
            .any(|(ext, expected)| {
                !Arc::ptr_eq(&ext.arena, &expected.arena)
                    || ext.node != expected.node
                    || ext.header().flags & (NodeFlags::HAS_ERROR | NodeFlags::IS_INCOMPLETE) != 0
                    || ext.header().ctx_hazard_mask() != 0
            })
        {
            return None;
        }
        let stubs = events
            .iter()
            .filter(|e| e.tag() == EventTag::BoundaryEnter)
            .map(|ev| BoundaryStubData {
                boundary_id: BoundaryId(((ev.extra as u64) << 32) | ev.payload_a as u64),
                rule_id: RuleId(ev.payload_b as u16),
            })
            .collect::<Vec<_>>();
        if stubs.len() != externals.len() {
            return None;
        }
        let mut nodes = arena.nodes.clone();
        let mut slots = arena.slots.clone();
        for i in 0..nodes.len() {
            let mut lost = 0;
            for slot in &mut slots[arena.node_slots_range(NodeId(i as u32))] {
                match slot.decode() {
                    DecodedSlot::LocalNode(j) => {
                        lost += arena.nodes[j as usize].text_len - nodes[j as usize].text_len
                    }
                    DecodedSlot::External(j) => {
                        lost += externals[j as usize].text_len().0;
                        *slot = TaggedSlot::boundary_stub(j);
                    }
                    _ => {}
                }
            }
            nodes[i].text_len = nodes[i].text_len.checked_sub(lost)?;
        }
        Some(live.with_erased_bodies(nodes, slots, stubs.into_boxed_slice()))
    }

    /// Builds the live tree, the erased skeleton used by Salsa and the boundary table.
    pub fn build_dual_view(
        source: &'a str,
        events: &[FlatEvent],
        boundary_metas: &[BoundaryEventMeta],
        reused_boundaries: &[BoundaryEntry],
        cfg: TreeSinkConfig<'a>,
    ) -> DualViewOutput {
        let mut live_events = Vec::with_capacity(events.len());
        let mut erased_events = Vec::with_capacity(events.len());
        let mut entries = Vec::new();
        let mut prebuilt_externals = Vec::new();
        let mut diagnostics = Vec::new();

        Self::split_dual_view_events(
            source,
            events,
            boundary_metas,
            reused_boundaries,
            cfg,
            &mut live_events,
            &mut erased_events,
            &mut entries,
            &mut prebuilt_externals,
            &mut diagnostics,
        );

        let (live_root, live_diags) = Self::build_subtree_with_diags(
            source,
            &live_events,
            &prebuilt_externals,
            cfg,
            Vec::new(),
        );
        diagnostics.extend(live_diags);
        let erased_skeleton =
            Self::erase_body_slots(&live_root, &erased_events, &prebuilt_externals)
                .unwrap_or_else(|| Self::build_subtree_only(source, &erased_events, &[], cfg));
        debug_assert_eq!(
            erased_skeleton.arena.structural_digest,
            Self::build_subtree_only(source, &erased_events, &[], cfg)
                .arena
                .structural_digest
        );
        let skeleton_ast_ids = Arc::new(LocalAstIdMap::build(cfg.boundary_id, &erased_skeleton));
        entries.sort_by_key(|e| (e.lex_range.start().0, e.lex_range.end().0));
        DualViewOutput {
            live_root,
            erased_skeleton,
            skeleton_ast_ids,
            boundaries: Arc::new(BoundaryTable {
                list: None,
                entries: entries.into_boxed_slice(),
            }),
            diagnostics,
        }
    }

    // A Pratt parent link can wrap a cover node after it has already
    // recorded a diagnostic. Both paths must retain the original flags.
    #[inline(always)]
    fn open_node(&mut self, ev: FlatEvent) {
        let mut low_flags = if ev.is_list() {
            NodeFlags::IS_LIST as u8
        } else {
            0
        };
        if ev.extra & FlatEvent::EXTRA_ERRORS != 0 {
            low_flags |= (NodeFlags::HAS_ERROR | NodeFlags::IS_INCOMPLETE) as u8;
            self.report_cover_error(ev);
        }
        let slots_start = self.frame_slots.len();
        self.frames.push(OpenFrame {
            kind: ev.kind() as u16,
            low_flags,
            ctx_hazard: ev.ctx_hazard_mask(),
            text_len: 0,
            slots_start,
        });
    }

    #[cold]
    fn report_cover_error(&mut self, ev: FlatEvent) {
        let msg = if ev.extra & FlatEvent::EXTRA_BAD_LHS != 0 {
            "invalid assignment left-hand side"
        } else if ev.extra & FlatEvent::EXTRA_BAD_BINDING != 0 {
            "expected a binding pattern"
        } else if ev.extra & FlatEvent::EXTRA_MISMATCH != 0 {
            "closing name does not match opening name"
        } else if ev.extra & FlatEvent::EXTRA_BAD_HEADER != 0 {
            "invalid control-flow header"
        } else {
            "mixed named and unnamed parameters"
        };
        let code = if ev.extra & FlatEvent::EXTRA_BAD_LHS != 0 {
            lignin_base::DiagnosticCode::INVALID_LHS
        } else {
            lignin_base::DiagnosticCode::PARSE_ERROR
        };
        self.sink_diagnostics.push(lignin_base::Diagnostic::error(
            code,
            msg,
            lignin_base::TextRange::empty(lignin_base::TextSize(ev.payload_b)),
        ));
    }

    fn finish_node(&mut self) -> NodeId {
        let mut frame = self.frames.pop().expect("balanced Finish event");
        // Recovery can emit a regular Start/Finish pair to retain unmatched
        // tokens. These nodes must invalidate the fragment just like Error events.
        if frame.kind == BOGUS_NODE {
            frame.low_flags |=
                (NodeFlags::HAS_ERROR | NodeFlags::IS_INCOMPLETE | NodeFlags::IS_BOGUS) as u8;
        }
        let slot_slice = &self.frame_slots[frame.slots_start..];
        // An empty slot preserves the parent's field indices without a 12-byte list header.
        if !self.frames.is_empty()
            && (frame.low_flags & (NodeFlags::IS_LIST as u8)) != 0
            && (frame.low_flags & (NodeFlags::HAS_ERROR as u8)) == 0
            && slot_slice.is_empty()
        {
            self.frame_slots.truncate(frame.slots_start);
            self.frame_slots.push(TaggedSlot::empty());
            return NodeId(u32::MAX);
        }
        // Check `@validate-lhs` against the allowed node kinds when closing the node.
        if let Some(validate_fn) = self.cfg.validate_lhs {
            for (sidx, &s) in slot_slice.iter().enumerate() {
                let child_kind = match s.decode() {
                    crate::green::DecodedSlot::LocalNode(nid) => {
                        Some(self.nodes[nid as usize].kind)
                    }
                    crate::green::DecodedSlot::External(eidx) => {
                        Some(self.externals[eidx as usize].kind())
                    }
                    _ => None,
                };
                if let Some(ck) = child_kind
                    && !validate_fn(frame.kind, sidx, ck)
                {
                    frame.low_flags |= (NodeFlags::HAS_ERROR | NodeFlags::IS_INCOMPLETE) as u8;
                    self.sink_diagnostics.push(lignin_base::Diagnostic::error(
                        lignin_base::DiagnosticCode::PARSE_ERROR,
                        format!(
                            "invalid assignment left-hand side (node kind {}, slot {}, child kind {})",
                            frame.kind, sidx, ck
                        ),
                        lignin_base::TextRange::new(
                            lignin_base::TextSize(0),
                            lignin_base::TextSize(frame.text_len),
                        ),
                    ));
                }
            }
        }
        let node_id = NodeId(self.nodes.len() as u32);
        let ctx_mask = match self
            .cfg
            .contexts
            .binary_search_by_key(&frame.kind, |entry| entry.0)
        {
            Ok(pos) => {
                let (_, mask, reset) = self.cfg.contexts[pos];
                if reset { 0 } else { frame.ctx_hazard | mask }
            }
            Err(_) => frame.ctx_hazard,
        };
        self.slots.extend_from_slice(slot_slice);
        self.frame_slots.truncate(frame.slots_start);
        let slots_end = self.slots.len() as u32;
        self.nodes.push(NodeHeader::new(
            frame.kind,
            frame.low_flags,
            ctx_mask,
            frame.text_len,
            slots_end,
        ));
        if self.last_token_depth > self.frames.len() {
            self.last_token_depth = self.frames.len();
            self.last_closed_tail_nodes.push(node_id);
        }
        if let Some(parent) = self.frames.last_mut() {
            self.frame_slots.push(TaggedSlot::local_node(node_id.0));
            parent.text_len += frame.text_len;
            parent.low_flags |=
                frame.low_flags & (NodeFlags::HAS_ERROR | NodeFlags::IS_INCOMPLETE) as u8;
            parent.ctx_hazard |= ctx_mask;
        }
        node_id
    }

    fn flush_token(&mut self, kind: u16, offset: u32, len: u32, dynamic_text: bool) {
        core::mem::swap(&mut self.pending_trivia, &mut self.tmp_trivia);
        core::mem::swap(&mut self.pending_virtuals, &mut self.tmp_virtuals);
        let mut triv_cursor = 0usize;
        if !self.tmp_virtuals.is_empty() {
            // Use each DEDENT's indentation threshold to place trailing comments.
            let has_any_before = self.tmp_virtuals.iter().any(|v| v.before_trivia);
            if has_any_before {
                let mut g_idx = 0usize;
                let has_dedent_threshold = self
                    .tmp_virtuals
                    .iter()
                    .any(|v| v.before_trivia && v.threshold_col != u32::MAX);
                if has_dedent_threshold {
                    split_trivia_lines_into(
                        &self.tmp_trivia,
                        self.source,
                        !self.tokens.is_empty(),
                        &mut self.tmp_line_groups,
                    );
                } else {
                    self.tmp_line_groups.clear();
                }
                for vi in 0..self.tmp_virtuals.len() {
                    let v = self.tmp_virtuals[vi];
                    if v.before_trivia {
                        if v.threshold_col == u32::MAX {
                            // If line 0 is an inline trailing comment/newline on the previous token's line,
                            // keep it before NEWLINE(u32::MAX) so inner block comments start at col 0.
                            if let Some(g0) = self.tmp_line_groups.get(g_idx)
                                && g0.is_inline_tail
                                && g0.has_comment
                            {
                                let slice_end = g0.end;
                                let lead_bytes =
                                    self.append_trivia_range(triv_cursor, slice_end, false);
                                self.emit_virtual_only(v.kind, lead_bytes);
                                triv_cursor = slice_end;
                                g_idx += 1;
                            } else {
                                self.emit_virtual_only(v.kind, 0);
                            }
                        } else {
                            let end_group = find_dedent_comment_end(
                                &self.tmp_line_groups[g_idx..],
                                v.threshold_col,
                                v.metric,
                            );
                            let slice_end = if end_group == 0 {
                                triv_cursor
                            } else {
                                self.tmp_line_groups[g_idx + end_group - 1].end
                            };
                            let lead_bytes =
                                self.append_trivia_range(triv_cursor, slice_end, false);
                            self.emit_virtual_only(v.kind, lead_bytes);
                            triv_cursor = slice_end;
                            g_idx += end_group;
                        }
                    } else {
                        self.emit_virtual_only(v.kind, 0);
                    }
                }
            } else {
                for vi in 0..self.tmp_virtuals.len() {
                    let vk = self.tmp_virtuals[vi].kind;
                    self.emit_virtual_only(vk, 0);
                }
            }
        }

        // Split trivia at the first newline when no DEDENT has claimed it and no external slot
        // separates it from the previous token.
        if self.tmp_virtuals.is_empty()
            && !self.tmp_trivia.is_empty()
            && !self.tokens.is_empty()
            && !self.last_emitted_was_external
            && let Some(nl_pos) = self
                .tmp_trivia
                .iter()
                .position(|t| t.kind == TriviaKind::Newline)
        {
            let split_at = nl_pos + 1;
            let tail_bytes = self.append_trivia_range(0, split_at, true);
            if let Some(last_tok) = self.tokens.last_mut() {
                *last_tok = TokenData::new(
                    last_tok.kind(),
                    last_tok.flags(),
                    last_tok.token_text_end(),
                    self.trivia.len() as u32,
                );
            }
            self.add_trailing_len(tail_bytes);
            triv_cursor = split_at;
        }
        self.last_closed_tail_nodes.clear();
        self.last_token_depth = self.frames.len();
        self.last_emitted_was_external = false;

        let triv_len = self.tmp_trivia.len();
        let lead_bytes = self.append_trivia_range(triv_cursor, triv_len, false);
        self.tmp_trivia.clear();
        self.tmp_virtuals.clear();
        let text_bytes = if dynamic_text {
            let s = &self.source[offset as usize..(offset + len) as usize];
            self.token_text.push_str(s);
            len
        } else {
            (self.cfg.static_token_text)(kind).map_or(len, |s| s.len() as u32)
        };
        let flags = if dynamic_text {
            TokenFlags::HAS_DYNAMIC_TEXT
        } else {
            0
        };
        let tok_idx = self.tokens.len() as u32;
        self.tokens.push(TokenData::new(
            kind,
            flags,
            self.token_text.len() as u32,
            self.trivia.len() as u32,
        ));
        if let Some(f) = self.frames.last_mut() {
            self.frame_slots.push(TaggedSlot::local_token(tok_idx));
            f.text_len += lead_bytes + text_bytes;
        }
    }

    #[inline]
    fn append_trivia_range(&mut self, start_idx: usize, end_idx: usize, is_trailing: bool) -> u32 {
        let mut added_bytes = 0u32;
        for i in start_idx..end_idx {
            let t = self.tmp_trivia[i];
            let s = t.offset as usize;
            let e = (t.offset + t.len) as usize;
            self.trivia_text.push_str(&self.source[s..e]);
            added_bytes += t.len;
            self.trivia.push(TriviaData::new(
                t.kind,
                is_trailing,
                self.trivia_text.len() as u32,
            ));
        }
        added_bytes
    }

    #[inline]
    fn emit_virtual_only(&mut self, kind: u16, lead_bytes: u32) -> u32 {
        let tok_idx = self.tokens.len() as u32;
        self.tokens.push(TokenData::new(
            kind,
            TokenFlags::IS_VIRTUAL,
            self.token_text.len() as u32,
            self.trivia.len() as u32,
        ));
        if lead_bytes != 0 {
            self.virtual_lengths.push((tok_idx, lead_bytes));
        }
        self.last_emitted_was_external = false;
        tok_idx
    }

    fn add_trailing_len(&mut self, len: u32) {
        for &id in &self.last_closed_tail_nodes {
            self.nodes[id.0 as usize].text_len += len;
        }
        if self.last_token_depth > 0 {
            self.frames[self.last_token_depth - 1].text_len += len;
        }
    }

    fn flush_trailing_at_eof(&mut self) {
        core::mem::swap(&mut self.pending_trivia, &mut self.tmp_trivia);
        core::mem::swap(&mut self.pending_virtuals, &mut self.tmp_virtuals);

        let mut triv_cursor = 0usize;
        if !self.tmp_virtuals.is_empty() {
            split_trivia_lines_into(
                &self.tmp_trivia,
                self.source,
                !self.tokens.is_empty(),
                &mut self.tmp_line_groups,
            );
            let mut g_idx = 0usize;
            for vi in 0..self.tmp_virtuals.len() {
                let v = self.tmp_virtuals[vi];
                if v.before_trivia && v.threshold_col != u32::MAX {
                    let end_group = find_dedent_comment_end(
                        &self.tmp_line_groups[g_idx..],
                        v.threshold_col,
                        v.metric,
                    );
                    let slice_end = if end_group == 0 {
                        triv_cursor
                    } else {
                        self.tmp_line_groups[g_idx + end_group - 1].end
                    };
                    let lead_bytes = self.append_trivia_range(triv_cursor, slice_end, false);
                    self.emit_virtual_only(v.kind, lead_bytes);
                    triv_cursor = slice_end;
                    g_idx += end_group;
                } else if v.before_trivia
                    && v.threshold_col == u32::MAX
                    && let Some(g0) = self.tmp_line_groups.get(g_idx)
                    && g0.is_inline_tail
                    && g0.has_comment
                {
                    let slice_end = g0.end;
                    let lead_bytes = self.append_trivia_range(triv_cursor, slice_end, false);
                    self.emit_virtual_only(v.kind, lead_bytes);
                    triv_cursor = slice_end;
                    g_idx += 1;
                } else {
                    self.emit_virtual_only(v.kind, 0);
                }
            }
        }

        let triv_len = self.tmp_trivia.len();
        if triv_cursor < triv_len {
            let attach_to_prev = !self.last_emitted_was_external && !self.tokens.is_empty();
            let tail_bytes = self.append_trivia_range(triv_cursor, triv_len, attach_to_prev);
            if attach_to_prev && let Some(last_tok) = self.tokens.last_mut() {
                let updated = TokenData::new(
                    last_tok.kind(),
                    last_tok.flags(),
                    last_tok.token_text_end(),
                    self.trivia.len() as u32,
                );
                *last_tok = updated;
                if !self.tmp_virtuals.is_empty() {
                    self.virtual_lengths
                        .push(((self.tokens.len() - 1) as u32, tail_bytes));
                } else {
                    self.add_trailing_len(tail_bytes);
                }
            } else {
                let tok_idx = self.tokens.len() as u32;
                self.tokens.push(TokenData::new(
                    0,
                    TokenFlags::IS_VIRTUAL,
                    self.token_text.len() as u32,
                    self.trivia.len() as u32,
                ));
                self.last_emitted_was_external = false;
                if let Some(f) = self.frames.last_mut() {
                    self.frame_slots.push(TaggedSlot::local_token(tok_idx));
                    f.text_len += tail_bytes;
                }
            }
        }
        self.tmp_trivia.clear();
        self.tmp_virtuals.clear();
    }
}

struct TriviaLineGroup {
    end: usize,
    has_comment: bool,
    comment_cols: [u32; 3],
    is_inline_tail: bool,
}

fn split_trivia_lines_into(
    triv: &[PendingTrivia],
    source: &str,
    starts_after_real_token: bool,
    groups: &mut Vec<TriviaLineGroup>,
) {
    groups.clear();
    let mut start = 0usize;
    let mut has_comment = false;
    let mut cols = [0u32; 3];
    let mut line_has_non_ws = false;
    let mut comment_cols = [0u32; 3];
    let mut is_first_line = starts_after_real_token;

    for (i, t) in triv.iter().enumerate() {
        let s = &source[t.offset as usize..(t.offset + t.len) as usize];
        match t.kind {
            TriviaKind::Newline => {
                groups.push(TriviaLineGroup {
                    end: i + 1,
                    has_comment,
                    comment_cols,
                    is_inline_tail: is_first_line,
                });
                is_first_line = false;
                start = i + 1;
                has_comment = false;
                cols = [0; 3];
                line_has_non_ws = false;
                comment_cols = [0; 3];
            }
            TriviaKind::LineComment | TriviaKind::BlockComment => {
                if !line_has_non_ws {
                    comment_cols = cols;
                    line_has_non_ws = true;
                }
                has_comment = true;
            }
            TriviaKind::Space => {
                if !line_has_non_ws {
                    // One trivia group may be tested against several nested dedents.
                    for b in s.bytes() {
                        cols[0] = if b == b'\t' {
                            (cols[0] / 8 + 1) * 8
                        } else {
                            cols[0] + 1
                        };
                    }
                    cols[1] += s.chars().count() as u32;
                    cols[2] += s.len() as u32;
                }
            }
            _ => {
                line_has_non_ws = true;
            }
        }
    }
    if start < triv.len() {
        groups.push(TriviaLineGroup {
            end: triv.len(),
            has_comment,
            comment_cols,
            is_inline_tail: is_first_line,
        });
    }
}

/// Returns the exclusive end of the run of comments indented to at least `threshold_col`. Blank
/// lines may separate the comments.
fn find_dedent_comment_end(groups: &[TriviaLineGroup], threshold_col: u32, metric: u8) -> usize {
    let mut last_comment_end = 0usize;
    for (i, g) in groups.iter().enumerate() {
        if g.is_inline_tail {
            continue;
        }
        if g.has_comment {
            if g.comment_cols[metric as usize] >= threshold_col {
                last_comment_end = i + 1;
            } else {
                break;
            }
        }
    }
    last_comment_end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::HostRuntime;
    use crate::green::DecodedSlot;

    fn static_tok(kind: u16) -> Option<&'static str> {
        match kind {
            1 => Some("("),
            2 => Some(")"),
            _ => None,
        }
    }

    #[test]
    fn each_dedent_uses_its_own_metric() {
        let mut groups = Vec::new();
        split_trivia_lines_into(
            &[
                PendingTrivia {
                    kind: TriviaKind::Space,
                    offset: 0,
                    len: 3,
                },
                PendingTrivia {
                    kind: TriviaKind::LineComment,
                    offset: 3,
                    len: 1,
                },
            ],
            "\t\u{a0}#",
            false,
            &mut groups,
        );
        assert_eq!(find_dedent_comment_end(&groups, 4, 0), 1);
        assert_eq!(find_dedent_comment_end(&groups, 3, 1), 0);
        assert_eq!(find_dedent_comment_end(&groups, 3, 2), 1);
    }

    #[test]
    fn trailing_newline_counts_only_toward_the_previous_sibling() {
        let source = "a\r\n b\n";
        let mut rt = HostRuntime::new();
        rt.start_node(10, false, 0);
        rt.start_node(11, false, 0);
        rt.start_node(12, false, 0);
        rt.push_token(20, 0, 1, true);
        rt.finish_node();
        rt.finish_node();
        rt.push_empty();
        rt.start_node(13, false, 0);
        rt.push_trivia(TriviaKind::Newline as u8, 1, 2);
        rt.push_trivia(TriviaKind::Space as u8, 3, 1);
        rt.push_token(20, 4, 1, true);
        rt.finish_node();
        rt.push_trivia(TriviaKind::Newline as u8, 5, 1);
        rt.finish_node();
        let tree = TreeSink::build(source, &rt.events, TreeSinkConfig::simple(static_tok)).subtree;
        assert_eq!(tree.text(static_tok), source);
        let lengths: Vec<_> = tree.arena.nodes.iter().map(|n| n.text_len).collect();
        assert_eq!(lengths, [3, 3, 3, 6]);
    }

    #[test]
    fn lossless_round_trip_and_precede() {
        let src = " ( a ) ; tail\n";
        let mut rt = HostRuntime::new();
        rt.start_node(10, false, 0); // Root
        let m = rt.start_node(11, false, 0); // Inner
        rt.push_trivia(TriviaKind::Space as u8, 0, 1);
        rt.push_token(1, 1, 1, false);
        rt.push_trivia(TriviaKind::Space as u8, 2, 1);
        rt.push_token(20, 3, 1, true);
        rt.push_trivia(TriviaKind::Space as u8, 4, 1);
        rt.push_token(2, 5, 1, false);
        rt.precede(m, 12); // Wrap Inner in Outer
        rt.finish_node();
        rt.push_trivia(TriviaKind::Space as u8, 6, 1);
        rt.push_trivia(TriviaKind::LineComment as u8, 7, 6);
        rt.push_trivia(TriviaKind::Newline as u8, 13, 1);
        rt.finish_node();

        let out = TreeSink::build(src, &rt.events, TreeSinkConfig::simple(static_tok));
        assert_eq!(out.subtree.text(static_tok), src);
        // Root -> [Outer(12)]
        let root_slots = out.subtree.arena.node_slots(out.subtree.node);
        assert_eq!(root_slots.len(), 1);
        if let DecodedSlot::LocalNode(outer) = root_slots[0].decode() {
            assert_eq!(out.subtree.arena.nodes[outer as usize].kind, 12);
        } else {
            panic!("expected LocalNode");
        }
    }

    #[test]
    fn multilevel_dedent_comment_stratification() {
        // Inner block at col 8, middle block at col 4, outer at col 0
        let src = "stmt\n        # inner comment\n    # middle comment\n# outer comment\nnext";
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0);
        rt.push_token(10, 0, 4, true); // stmt
        rt.push_trivia(TriviaKind::Newline as u8, 4, 1);
        rt.push_trivia(TriviaKind::Space as u8, 5, 8);
        rt.push_trivia(TriviaKind::LineComment as u8, 13, 15);
        rt.push_trivia(TriviaKind::Newline as u8, 28, 1);
        rt.push_trivia(TriviaKind::Space as u8, 29, 4);
        rt.push_trivia(TriviaKind::LineComment as u8, 33, 16);
        rt.push_trivia(TriviaKind::Newline as u8, 49, 1);
        rt.push_trivia(TriviaKind::LineComment as u8, 50, 15);
        rt.push_trivia(TriviaKind::Newline as u8, 65, 1);
        rt.push_virtual_before_trivia(98, u32::MAX); // NEWLINE(u32::MAX)
        rt.push_virtual_before_trivia(99, 8); // DEDENT(8)
        rt.push_virtual_before_trivia(99, 4); // DEDENT(4)
        rt.push_token(10, 66, 4, true); // next
        rt.finish_node();

        let out = TreeSink::build(src, &rt.events, TreeSinkConfig::simple(static_tok));
        assert_eq!(out.subtree.text(static_tok), src);

        // tokens: [stmt(0), NEWLINE(1), DEDENT(8)(2), DEDENT(4)(3), next(4)]
        let arena = &out.subtree.arena;
        assert_eq!(arena.tokens.len(), 5);
        let d8_lead = arena.split_token_trivia(2).0;
        let d8_text: String = d8_lead.map(|i| arena.trivia_str(i)).collect();
        assert!(d8_text.contains("# inner comment"));
        assert!(!d8_text.contains("# middle comment"));

        let d4_lead = arena.split_token_trivia(3).0;
        let d4_text: String = d4_lead.map(|i| arena.trivia_str(i)).collect();
        assert!(d4_text.contains("# middle comment"));
        assert!(!d4_text.contains("# outer comment"));

        let next_lead = arena.split_token_trivia(4).0;
        let next_text: String = next_lead.map(|i| arena.trivia_str(i)).collect();
        assert!(next_text.contains("# outer comment"));
    }

    #[test]
    fn boundary_stub_erasure_isolates_digest() {
        let mut rt1 = HostRuntime::new();
        rt1.start_node(1, false, 0);
        rt1.events
            .push(FlatEvent::new(EventTag::BoundaryEnter, 0, 42, 7, 0));
        rt1.finish_node();
        let out1 = TreeSink::build("", &rt1.events, TreeSinkConfig::simple(static_tok));

        let mut rt2 = HostRuntime::new();
        rt2.start_node(1, false, 0);
        rt2.events
            .push(FlatEvent::new(EventTag::BoundaryEnter, 0, 42, 7, 0));
        rt2.finish_node();
        let out2 = TreeSink::build(
            "ignored body edit",
            &rt2.events,
            TreeSinkConfig::simple(static_tok),
        );

        assert_eq!(
            out1.subtree.arena.structural_digest,
            out2.subtree.arena.structural_digest
        );
        assert_eq!(out1.subtree.text_len().raw(), 0);
    }

    #[test]
    fn chained_precede_does_not_double_open() {
        let src = "x";
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0); // Root
        let m0 = rt.start_node(2, false, 0); // Leaf
        rt.push_token(10, 0, 1, true);
        let m1 = rt.precede(m0, 3); // Mid
        let _m2 = rt.precede(m1, 4); // Outer
        rt.finish_node(); // finish Leaf
        rt.finish_node(); // finish Mid
        rt.finish_node(); // finish Outer
        rt.finish_node(); // finish Root

        let out = TreeSink::build(src, &rt.events, TreeSinkConfig::simple(static_tok));
        assert_eq!(out.subtree.text(static_tok), src);
        // Root should have exactly 1 child (Outer=4), not duplicate Start nodes
        let root_slots = out.subtree.arena.node_slots(out.subtree.node);
        assert_eq!(root_slots.len(), 1);
        if let DecodedSlot::LocalNode(outer) = root_slots[0].decode() {
            assert_eq!(out.subtree.arena.nodes[outer as usize].kind, 4);
        } else {
            panic!("expected Outer LocalNode");
        }
    }

    #[test]
    fn non_eof_trailing_trivia_split_is_lossless() {
        let src = "a # comment\n  b";
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0);
        rt.push_token(10, 0, 1, true); // a
        rt.push_trivia(TriviaKind::Space as u8, 1, 1);
        rt.push_trivia(TriviaKind::LineComment as u8, 2, 9);
        rt.push_trivia(TriviaKind::Newline as u8, 11, 1);
        rt.push_trivia(TriviaKind::Space as u8, 12, 2);
        rt.push_token(10, 14, 1, true); // b
        rt.finish_node();

        let out = TreeSink::build(src, &rt.events, TreeSinkConfig::simple(static_tok));
        assert_eq!(out.subtree.text(static_tok), src);
        let arena = &out.subtree.arena;
        let (_, a_trail) = arena.split_token_trivia(0);
        let a_trail_txt: String = a_trail.map(|i| arena.trivia_str(i)).collect();
        assert_eq!(a_trail_txt, " # comment\n");
        let (b_lead, _) = arena.split_token_trivia(1);
        let b_lead_txt: String = b_lead.map(|i| arena.trivia_str(i)).collect();
        assert_eq!(b_lead_txt, "  ");
    }

    #[test]
    fn dual_view_erases_boundary_body_in_skeleton() {
        let src = "fn f() { x }";
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0);
        rt.push_token(10, 0, 6, true); // "fn f()"
        let meta = rt.enter_boundary(
            BoundaryId(77),
            RuleId(3),
            true,
            true,
            6,
            ParseBoundaryState::default(),
        );
        rt.start_node(2, false, 0);
        rt.push_token(10, 6, 6, true); // " { x }"
        rt.finish_node();
        rt.exit_boundary(meta, 12, ParseBoundaryState::default(), None);
        rt.finish_node();

        let dv = TreeSink::build_dual_view(
            src,
            &rt.events,
            &rt.boundary_metas,
            &rt.reused_boundaries,
            TreeSinkConfig::simple(static_tok),
        );
        assert_eq!(dv.live_root.text(static_tok), src);
        assert_eq!(dv.erased_skeleton.arena.boundary_stubs.len(), 1);
        assert_eq!(dv.boundaries.entries.len(), 1);
        assert_eq!(dv.boundaries.entries[0].id, BoundaryId(77));
        assert!(dv.boundaries.entries[0].has_member_write);
        // The live root keeps the erased boundary as an external subtree.
        assert_eq!(dv.live_root.arena.externals.len(), 1);
    }

    #[test]
    fn overflow_split_mounts_external_chunks_losslessly() {
        let src = "aaaaaaaabbbbbbbbcccccccc";
        let mut rt = HostRuntime::new();
        rt.start_node(1, true, 0); // List root
        for i in 0..3u32 {
            rt.start_node(2, false, 0);
            rt.push_token(10, i * 8, 8, true);
            rt.finish_node();
        }
        rt.finish_node();
        let mut cfg = TreeSinkConfig::simple(static_tok);
        cfg.max_token_text_bytes = 8; // force split after first 8B item
        let out = TreeSink::build(src, &rt.events, cfg);
        assert_eq!(out.subtree.text(static_tok), src);
        assert!(
            !out.subtree.arena.externals.is_empty(),
            "expected overflow chunk to spill into External GreenArena"
        );
    }

    #[test]
    fn dedent_inline_comment_does_not_break_inner_block_comment_stratification() {
        let src = "stmt # inline\n        # inner comment\n    # middle\n# outer\nnext";
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0);
        rt.push_token(10, 0, 4, true); // stmt
        rt.push_trivia(TriviaKind::Space as u8, 4, 1);
        rt.push_trivia(TriviaKind::LineComment as u8, 5, 8); // # inline
        rt.push_trivia(TriviaKind::Newline as u8, 13, 1);
        rt.push_trivia(TriviaKind::Space as u8, 14, 8);
        rt.push_trivia(TriviaKind::LineComment as u8, 22, 15); // # inner comment
        rt.push_trivia(TriviaKind::Newline as u8, 37, 1);
        rt.push_trivia(TriviaKind::Space as u8, 38, 4);
        rt.push_trivia(TriviaKind::LineComment as u8, 42, 8); // # middle
        rt.push_trivia(TriviaKind::Newline as u8, 50, 1);
        rt.push_trivia(TriviaKind::LineComment as u8, 51, 7); // # outer
        rt.push_trivia(TriviaKind::Newline as u8, 58, 1);
        rt.push_virtual_before_trivia(98, u32::MAX); // NEWLINE
        rt.push_virtual_before_trivia(99, 8); // DEDENT(8)
        rt.push_virtual_before_trivia(99, 4); // DEDENT(4)
        rt.push_token(10, 59, 4, true); // next
        rt.finish_node();

        let out = TreeSink::build(src, &rt.events, TreeSinkConfig::simple(static_tok));
        assert_eq!(out.subtree.text(static_tok), src);
        let arena = &out.subtree.arena;
        let d8_text: String = arena
            .split_token_trivia(2)
            .0
            .map(|i| arena.trivia_str(i))
            .collect();
        assert!(d8_text.contains("# inner comment"), "d8_text={d8_text:?}");
        assert!(!d8_text.contains("# middle"));
        let d4_text: String = arena
            .split_token_trivia(3)
            .0
            .map(|i| arena.trivia_str(i))
            .collect();
        assert!(d4_text.contains("# middle"), "d4_text={d4_text:?}");
        assert!(!d4_text.contains("# outer"));
    }

    #[test]
    fn recovery_nodes_invalidate_an_otherwise_lossless_fragment() {
        let mut rt = HostRuntime::new();
        rt.start_node(100, false, 0);
        rt.start_node(BOGUS_NODE, false, 0);
        rt.push_token(10, 0, 3, true);
        rt.finish_node();
        rt.finish_node();
        let out = TreeSink::build("bad", &rt.events, TreeSinkConfig::simple(static_tok));
        assert_eq!(out.subtree.text(static_tok), "bad");
        assert!(out.subtree.arena.nodes[0].is_bogus());
        assert!(out.subtree.header().has_error());
        assert!(out.subtree.header().is_incomplete());
        assert!(!out.subtree.header().is_bogus());
    }

    #[test]
    fn validate_lhs_emits_diagnostic_and_marks_error() {
        let src = "12";
        let mut rt = HostRuntime::new();
        rt.start_node(100, false, 0); // AssignStmt
        rt.start_node(200, false, 0); // Disallowed LiteralExpr
        rt.push_token(10, 0, 2, true);
        rt.finish_node();
        rt.finish_node();
        let mut cfg = TreeSinkConfig::simple(static_tok);
        cfg.validate_lhs = Some(|nk, slot, ck| !(nk == 100 && slot == 0 && ck == 200));
        let out = TreeSink::build(src, &rt.events, cfg);
        assert!(out.subtree.header().has_error());
        assert_eq!(out.diagnostics.len(), 1);
    }
}
