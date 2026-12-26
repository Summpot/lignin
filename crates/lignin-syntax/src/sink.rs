//! 单遍 TreeSink：将扁平 FlatEvent 流组装为紧凑 GreenArena、LocalAstIdMap 与 StructuralDigest128
//! 支持：
//!   - Pratt Precede forward_parent 链解析
//!   - 双锚点 Trivia 归属（AtToken vs BeforeTrivia）
//!   - 多级 DEDENT 阈值分层尾注释切分（规格 03 §1.3）
//!   - 自底向上 HAS_ERROR / IS_INCOMPLETE / ctx_hazard_mask 汇总

use std::sync::Arc;

use lignin_base::{BoundaryId, NodeId, RuleId};

use crate::abi::{EventTag, FlatEvent};
use crate::ast_id::LocalAstIdMap;
use crate::green::{
    BoundaryStubData, GreenArena, GreenSubtree, NodeFlags, NodeHeader, TaggedSlot, TokenData,
    TokenFlags, TriviaData, TriviaKind, compute_structural_digest,
};

pub type StaticTokenTextFn = fn(u16) -> Option<&'static str>;

#[derive(Clone, Copy, Debug)]
pub struct TreeSinkConfig {
    pub boundary_id: BoundaryId,
    pub static_token_text: StaticTokenTextFn,
    /// 若某节点 kind 的位在 ctx_reset_kinds 中为 true，则清零其 ctx_hazard_mask
    pub is_ctx_reset_kind: fn(u16) -> bool,
}

impl TreeSinkConfig {
    pub fn simple(static_token_text: StaticTokenTextFn) -> Self {
        Self {
            boundary_id: BoundaryId::ROOT,
            static_token_text,
            is_ctx_reset_kind: |_| false,
        }
    }
}

pub struct TreeSinkOutput {
    pub subtree: GreenSubtree,
    pub ast_ids: LocalAstIdMap,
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
    threshold_col_8: u32,
}

struct OpenFrame {
    kind: u16,
    low_flags: u8,
    ctx_hazard: u8,
    text_len: u32,
    slots: Vec<TaggedSlot>,
}

pub struct TreeSink<'a> {
    source: &'a str,
    cfg: TreeSinkConfig,
    nodes: Vec<NodeHeader>,
    slots: Vec<TaggedSlot>,
    tokens: Vec<TokenData>,
    trivia: Vec<TriviaData>,
    token_text: String,
    trivia_text: String,
    externals: Vec<GreenSubtree>,
    boundary_stubs: Vec<BoundaryStubData>,
    frames: Vec<OpenFrame>,
    pending_trivia: Vec<PendingTrivia>,
    pending_virtuals: Vec<PendingVirtual>,
}

impl<'a> TreeSink<'a> {
    pub fn build(source: &'a str, events: &[FlatEvent], cfg: TreeSinkConfig) -> TreeSinkOutput {
        let mut sink = Self {
            source,
            cfg,
            nodes: Vec::with_capacity(events.len() / 2 + 1),
            slots: Vec::with_capacity(events.len()),
            tokens: Vec::with_capacity(events.len() / 2),
            trivia: Vec::with_capacity(events.len() / 2),
            token_text: String::new(),
            trivia_text: String::new(),
            externals: Vec::new(),
            boundary_stubs: Vec::new(),
            frames: Vec::new(),
            pending_trivia: Vec::new(),
            pending_virtuals: Vec::new(),
        };

        // 预处理 forward_parent 链（Precede）
        let mut forward_parents = Vec::new();
        let mut i = 0;
        let n = events.len();
        while i < n {
            let ev = events[i];
            match ev.tag() {
                EventTag::Start => {
                    if ev.payload_a != 0 {
                        forward_parents.clear();
                        let mut cur = i;
                        loop {
                            forward_parents.push(events[cur]);
                            let jump = events[cur].payload_a as usize;
                            if jump == 0 {
                                break;
                            }
                            cur += jump;
                        }
                        // 从最外层祖先向内开节点
                        for ancestor in forward_parents.iter().rev() {
                            let low_flags = if ancestor.is_list() {
                                NodeFlags::IS_LIST as u8
                            } else {
                                0
                            };
                            sink.frames.push(OpenFrame {
                                kind: ancestor.kind() as u16,
                                low_flags,
                                ctx_hazard: ancestor.ctx_hazard_mask(),
                                text_len: 0,
                                slots: Vec::new(),
                            });
                        }
                    } else {
                        let low_flags = if ev.is_list() {
                            NodeFlags::IS_LIST as u8
                        } else {
                            0
                        };
                        sink.frames.push(OpenFrame {
                            kind: ev.kind() as u16,
                            low_flags,
                            ctx_hazard: ev.ctx_hazard_mask(),
                            text_len: 0,
                            slots: Vec::new(),
                        });
                    }
                }
                EventTag::Finish => {
                    sink.finish_node();
                }
                EventTag::Trivia => {
                    sink.pending_trivia.push(PendingTrivia {
                        kind: TriviaKind::from_u8(ev.kind() as u8),
                        offset: ev.payload_a,
                        len: ev.payload_b,
                    });
                }
                EventTag::Virtual => {
                    sink.pending_virtuals.push(PendingVirtual {
                        kind: ev.kind() as u16,
                        before_trivia: ev.is_anchor_before_trivia(),
                        threshold_col_8: ev.payload_b,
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
                        f.slots.push(TaggedSlot::missing_required());
                        f.low_flags |= (NodeFlags::HAS_ERROR | NodeFlags::IS_INCOMPLETE) as u8;
                    }
                }
                EventTag::Empty => {
                    if let Some(f) = sink.frames.last_mut() {
                        f.slots.push(TaggedSlot::empty());
                    }
                }
                EventTag::Bogus => {
                    let offset = ev.payload_a;
                    let len = ev.payload_b;
                    sink.frames.push(OpenFrame {
                        kind: 0x0FFE, // 通用 Bogus/Error 节点保留 kind
                        low_flags: (NodeFlags::HAS_ERROR
                            | NodeFlags::IS_INCOMPLETE
                            | NodeFlags::IS_BOGUS) as u8,
                        ctx_hazard: 0,
                        text_len: 0,
                        slots: Vec::new(),
                    });
                    if len > 0 {
                        sink.flush_token(0x0FFD, offset, len, true);
                    }
                    sink.finish_node();
                }
                EventTag::BoundaryEnter => {
                    sink.boundary_stubs.push(BoundaryStubData {
                        boundary_id: BoundaryId(ev.payload_a as u64),
                        rule_id: RuleId(ev.payload_b as u16),
                    });
                    let stub_idx = (sink.boundary_stubs.len() - 1) as u32;
                    if let Some(f) = sink.frames.last_mut() {
                        f.slots.push(TaggedSlot::boundary_stub(stub_idx));
                    }
                }
                EventTag::BoundaryExit | EventTag::Tombstone => {}
            }
            i += 1;
        }

        // 若末尾残留 Trivia（如文件末尾空白/注释），挂载为上一个 Token 的 Trailing Trivia
        if !sink.pending_virtuals.is_empty() || !sink.pending_trivia.is_empty() {
            sink.flush_trailing_at_eof();
        }

        // 关闭任何未闭合帧（容错保护）
        while sink.frames.len() > 1 {
            sink.finish_node();
        }
        let root_node = if sink.frames.is_empty() {
            if sink.nodes.is_empty() {
                // 空文件兜底根节点
                sink.nodes.push(NodeHeader::new(0, 0, 0, 0, 0));
            }
            NodeId((sink.nodes.len() - 1) as u32)
        } else {
            sink.finish_node()
        };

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
        let subtree = GreenSubtree {
            arena,
            node: root_node,
        };
        let ast_ids = LocalAstIdMap::build(cfg.boundary_id, &subtree);
        TreeSinkOutput { subtree, ast_ids }
    }

    fn finish_node(&mut self) -> NodeId {
        let frame = self.frames.pop().expect("balanced Finish event");
        let node_id = NodeId(self.nodes.len() as u32);
        let ctx_mask = if (self.cfg.is_ctx_reset_kind)(frame.kind) {
            0
        } else {
            frame.ctx_hazard
        };
        self.slots.extend_from_slice(&frame.slots);
        let slots_end = self.slots.len() as u32;
        self.nodes.push(NodeHeader::new(
            frame.kind,
            frame.low_flags,
            ctx_mask,
            frame.text_len,
            slots_end,
        ));
        if let Some(parent) = self.frames.last_mut() {
            parent.slots.push(TaggedSlot::local_node(node_id.0));
            parent.text_len += frame.text_len;
            parent.low_flags |= frame.low_flags & (NodeFlags::HAS_ERROR | NodeFlags::IS_INCOMPLETE) as u8;
            parent.ctx_hazard |= ctx_mask;
        }
        node_id
    }

    fn append_trivia_slice(&mut self, items: &[PendingTrivia], is_trailing: bool) -> u32 {
        let mut added_bytes = 0u32;
        for t in items {
            let start = t.offset as usize;
            let end = (t.offset + t.len) as usize;
            let slice = &self.source[start..end];
            self.trivia_text.push_str(slice);
            added_bytes += t.len;
            self.trivia.push(TriviaData::new(
                t.kind,
                is_trailing,
                self.trivia_text.len() as u32,
            ));
        }
        added_bytes
    }

    fn emit_virtual_with_leading(&mut self, kind: u16, leading: &[PendingTrivia]) -> u32 {
        let lead_bytes = self.append_trivia_slice(leading, false);
        let tok_idx = self.tokens.len() as u32;
        self.tokens.push(TokenData::new(
            kind,
            TokenFlags::IS_VIRTUAL,
            self.token_text.len() as u32,
            self.trivia.len() as u32,
        ));
        if let Some(f) = self.frames.last_mut() {
            f.slots.push(TaggedSlot::local_token(tok_idx));
            f.text_len += lead_bytes;
        }
        tok_idx
    }

    fn flush_token(&mut self, kind: u16, offset: u32, len: u32, dynamic_text: bool) {
        let pending_triv = core::mem::take(&mut self.pending_trivia);
        let pending_virt = core::mem::take(&mut self.pending_virtuals);

        let mut triv_cursor = 0usize;
        if !pending_virt.is_empty() {
            // 规格 03 §1.3：按阈值序列分层切分多级 DEDENT 前导尾注释
            let mut has_any_before = false;
            for v in &pending_virt {
                if v.before_trivia {
                    has_any_before = true;
                    break;
                }
            }
            if has_any_before {
                let line_groups = split_trivia_lines(&pending_triv, self.source);
                let mut g_idx = 0usize;
                for v in &pending_virt {
                    if v.before_trivia {
                        if v.threshold_col_8 == u32::MAX {
                            self.emit_virtual_with_leading(v.kind, &[]);
                        } else {
                            // 吞并缩进列宽 >= threshold_col_8 的连续注释段
                            let end_group = find_dedent_comment_end(
                                &line_groups[g_idx..],
                                v.threshold_col_8,
                                self.source,
                            );
                            let slice_end = if end_group == 0 {
                                triv_cursor
                            } else {
                                line_groups[g_idx + end_group - 1].end
                            };
                            self.emit_virtual_with_leading(v.kind, &pending_triv[triv_cursor..slice_end]);
                            triv_cursor = slice_end;
                            g_idx += end_group;
                        }
                    } else {
                        // AtToken 虚拟 Token：把剩余前导 Trivia 留在真实 Token 之前
                        self.emit_virtual_with_leading(v.kind, &[]);
                    }
                }
            } else {
                for v in &pending_virt {
                    self.emit_virtual_with_leading(v.kind, &[]);
                }
            }
        }

        let lead_bytes = self.append_trivia_slice(&pending_triv[triv_cursor..], false);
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
            f.slots.push(TaggedSlot::local_token(tok_idx));
            f.text_len += lead_bytes + text_bytes;
        }
    }

    fn flush_trailing_at_eof(&mut self) {
        let pending_triv = core::mem::take(&mut self.pending_trivia);
        let pending_virt = core::mem::take(&mut self.pending_virtuals);

        let mut triv_cursor = 0usize;
        if !pending_virt.is_empty() {
            let line_groups = split_trivia_lines(&pending_triv, self.source);
            let mut g_idx = 0usize;
            for v in &pending_virt {
                if v.before_trivia && v.threshold_col_8 != u32::MAX {
                    let end_group = find_dedent_comment_end(
                        &line_groups[g_idx..],
                        v.threshold_col_8,
                        self.source,
                    );
                    let slice_end = if end_group == 0 {
                        triv_cursor
                    } else {
                        line_groups[g_idx + end_group - 1].end
                    };
                    self.emit_virtual_with_leading(v.kind, &pending_triv[triv_cursor..slice_end]);
                    triv_cursor = slice_end;
                    g_idx += end_group;
                } else {
                    self.emit_virtual_with_leading(v.kind, &[]);
                }
            }
        }

        if triv_cursor < pending_triv.len() {
            let tail_bytes = self.append_trivia_slice(&pending_triv[triv_cursor..], true);
            if let Some(last_tok) = self.tokens.last_mut() {
                let updated = TokenData::new(
                    last_tok.kind(),
                    last_tok.flags(),
                    last_tok.token_text_end(),
                    self.trivia.len() as u32,
                );
                *last_tok = updated;
                if let Some(f) = self.frames.last_mut() {
                    f.text_len += tail_bytes;
                }
            } else {
                // 纯空白/注释文件：创建一个零宽虚拟载体 Token 保持无损
                let tok_idx = self.tokens.len() as u32;
                self.tokens.push(TokenData::new(
                    0,
                    TokenFlags::IS_VIRTUAL,
                    self.token_text.len() as u32,
                    self.trivia.len() as u32,
                ));
                if let Some(f) = self.frames.last_mut() {
                    f.slots.push(TaggedSlot::local_token(tok_idx));
                    f.text_len += tail_bytes;
                }
            }
        }
    }
}

struct TriviaLineGroup {
    end: usize,
    has_comment: bool,
    comment_col_8: u32,
}

fn split_trivia_lines(triv: &[PendingTrivia], source: &str) -> Vec<TriviaLineGroup> {
    let mut groups = Vec::new();
    let mut start = 0usize;
    let mut has_comment = false;
    let mut col_8 = 0u32;
    let mut line_has_non_ws = false;
    let mut comment_col_8 = 0u32;

    for (i, t) in triv.iter().enumerate() {
        let s = &source[t.offset as usize..(t.offset + t.len) as usize];
        match t.kind {
            TriviaKind::Newline => {
                groups.push(TriviaLineGroup {
                    end: i + 1,
                    has_comment,
                    comment_col_8,
                });
                start = i + 1;
                has_comment = false;
                col_8 = 0;
                line_has_non_ws = false;
                comment_col_8 = 0;
            }
            TriviaKind::LineComment | TriviaKind::BlockComment => {
                if !line_has_non_ws {
                    comment_col_8 = col_8;
                    line_has_non_ws = true;
                }
                has_comment = true;
            }
            TriviaKind::Space => {
                if !line_has_non_ws {
                    for b in s.bytes() {
                        if b == b'\t' {
                            col_8 = (col_8 / 8 + 1) * 8;
                        } else {
                            col_8 += 1;
                        }
                    }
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
            comment_col_8,
        });
    }
    groups
}

/// 查找缩进列宽 >= threshold_col_8 的连续注释段结束组下标（允许段内空行）
fn find_dedent_comment_end(
    groups: &[TriviaLineGroup],
    threshold_col_8: u32,
    _source: &str,
) -> usize {
    let mut last_comment_end = 0usize;
    for (i, g) in groups.iter().enumerate() {
        if g.has_comment {
            if g.comment_col_8 >= threshold_col_8 {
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
    fn lossless_round_trip_and_precede() {
        let src = " ( a ) ; tail\n";
        let mut rt = HostRuntime::new(0, 0);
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
        let mut rt = HostRuntime::new(0, 0);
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
        rt.push_virtual_token(99, true, 8); // DEDENT(8)
        rt.push_virtual_token(99, true, 4); // DEDENT(4)
        rt.push_token(10, 66, 4, true); // next
        rt.finish_node();

        let out = TreeSink::build(src, &rt.events, TreeSinkConfig::simple(static_tok));
        assert_eq!(out.subtree.text(static_tok), src);

        // tokens: [stmt(0), DEDENT(8)(1), DEDENT(4)(2), next(3)]
        let arena = &out.subtree.arena;
        assert_eq!(arena.tokens.len(), 4);
        let d8_lead = arena.split_token_trivia(1).0;
        let d8_text: String = d8_lead.map(|i| arena.trivia_str(i)).collect();
        assert!(d8_text.contains("# inner comment"));
        assert!(!d8_text.contains("# middle comment"));

        let d4_lead = arena.split_token_trivia(2).0;
        let d4_text: String = d4_lead.map(|i| arena.trivia_str(i)).collect();
        assert!(d4_text.contains("# middle comment"));
        assert!(!d4_text.contains("# outer comment"));

        let next_lead = arena.split_token_trivia(3).0;
        let next_text: String = next_lead.map(|i| arena.trivia_str(i)).collect();
        assert!(next_text.contains("# outer comment"));
    }

    #[test]
    fn boundary_stub_erasure_isolates_digest() {
        let mut rt1 = HostRuntime::new(0, 0);
        rt1.start_node(1, false, 0);
        rt1.events.push(FlatEvent::new(EventTag::BoundaryEnter, 0, 42, 7, 0));
        rt1.finish_node();
        let out1 = TreeSink::build("", &rt1.events, TreeSinkConfig::simple(static_tok));

        let mut rt2 = HostRuntime::new(0, 0);
        rt2.start_node(1, false, 0);
        rt2.events.push(FlatEvent::new(EventTag::BoundaryEnter, 0, 42, 7, 0));
        rt2.finish_node();
        let out2 = TreeSink::build("ignored body edit", &rt2.events, TreeSinkConfig::simple(static_tok));

        assert_eq!(out1.subtree.arena.structural_digest, out2.subtree.arena.structural_digest);
        assert_eq!(out1.subtree.text_len().raw(), 0);
    }
}
