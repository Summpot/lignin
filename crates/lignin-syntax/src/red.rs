use std::sync::Arc;

use lignin_base::{TextRange, TextSize};

use crate::green::{DecodedSlot, GreenArena, GreenSubtree, NodeHeader, TaggedSlot, TriviaKind};

#[derive(Clone, Debug)]
struct RedParent {
    node: SyntaxNode,
    slot_index: usize,
}

/// An immutable red node handle with `'static + Send + Sync` bounds.
#[derive(Clone, Debug)]
pub struct SyntaxNode {
    green: GreenSubtree,
    offset: TextSize,
    parent: Option<Arc<RedParent>>,
}

impl PartialEq for SyntaxNode {
    fn eq(&self, other: &Self) -> bool {
        self.green.arena.structural_digest == other.green.arena.structural_digest
            && self.green.node == other.green.node
            && self.offset == other.offset
    }
}

impl Eq for SyntaxNode {}

impl core::hash::Hash for SyntaxNode {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.green.arena.structural_digest.hash(state);
        self.green.node.hash(state);
        self.offset.hash(state);
    }
}

#[derive(Clone, Debug)]
pub struct SyntaxToken {
    tok_idx: u32,
    offset: TextSize,
    slot_index: usize,
    parent: SyntaxNode,
}

#[derive(Clone, Debug)]
pub enum SyntaxElement {
    Node(SyntaxNode),
    Token(SyntaxToken),
}

impl SyntaxNode {
    #[inline]
    pub fn new_root(green: GreenSubtree) -> Self {
        Self {
            green,
            offset: TextSize(0),
            parent: None,
        }
    }

    #[inline]
    pub fn new_child(
        green: GreenSubtree,
        offset: TextSize,
        parent: SyntaxNode,
        slot_index: usize,
    ) -> Self {
        Self {
            green,
            offset,
            parent: Some(Arc::new(RedParent {
                node: parent,
                slot_index,
            })),
        }
    }

    #[inline]
    pub fn green(&self) -> &GreenSubtree {
        &self.green
    }

    #[inline]
    pub fn header(&self) -> NodeHeader {
        self.green.header()
    }

    #[inline]
    pub fn kind(&self) -> u16 {
        self.green.kind()
    }

    #[inline]
    pub fn text_range(&self) -> TextRange {
        TextRange::new(self.offset, self.offset + self.green.text_len())
    }

    /// Span from the first through the last nonempty token, excluding outer trivia.
    /// Returns `None` if the node contains only missing or virtual tokens and trivia.
    pub fn trimmed_range(&self, static_text: fn(u16) -> Option<&'static str>) -> Option<TextRange> {
        let range = self.text_range();
        let start = range.start + self.edge_trivia_len(static_text, false)?;
        let end = range.end - self.edge_trivia_len(static_text, true)?;
        Some(TextRange::new(start, end))
    }

    // Walk only the requested edge, including reused subtrees. Empty lists and
    // virtual terminators can precede the first or follow the last real token.
    fn edge_trivia_len(
        &self,
        static_text: fn(u16) -> Option<&'static str>,
        from_end: bool,
    ) -> Option<TextSize> {
        let root = &self.green;
        let mut stack =
            smallvec::SmallVec::<[(&GreenArena, std::slice::Iter<'_, TaggedSlot>); 8]>::new();
        stack.push((&root.arena, root.arena.node_slots(root.node).iter()));
        let mut skipped = 0;
        while let Some((arena, slots)) = stack.last_mut() {
            let arena = *arena;
            let next = if from_end {
                slots.next_back()
            } else {
                slots.next()
            };
            let Some(slot) = next else {
                stack.pop();
                continue;
            };
            match slot.decode() {
                DecodedSlot::LocalNode(n) => {
                    stack.push((arena, arena.node_slots(lignin_base::NodeId(n)).iter()));
                }
                DecodedSlot::External(e) => {
                    let child = &arena.externals[e as usize];
                    stack.push((&child.arena, child.arena.node_slots(child.node).iter()));
                }
                DecodedSlot::LocalToken(t) => {
                    if arena.token_str(t, static_text).is_empty() {
                        skipped += arena.token_byte_len(t, static_text).0;
                        continue;
                    }
                    let (leading, trailing) = arena.split_token_trivia(t);
                    for i in if from_end { trailing } else { leading } {
                        skipped += arena.trivia_str(i).len() as u32;
                    }
                    return Some(TextSize(skipped));
                }
                DecodedSlot::Empty
                | DecodedSlot::MissingRequired
                | DecodedSlot::BoundaryStub(_) => {}
            }
        }
        None
    }

    #[inline]
    pub fn has_errors(&self) -> bool {
        self.header().has_error()
    }

    #[inline]
    pub fn is_incomplete(&self) -> bool {
        self.header().is_incomplete()
    }

    #[inline]
    pub fn parent(&self) -> Option<SyntaxNode> {
        self.parent.as_ref().map(|p| p.node.clone())
    }

    #[inline]
    pub fn parent_slot_index(&self) -> Option<usize> {
        self.parent.as_ref().map(|p| p.slot_index)
    }

    #[inline]
    pub fn slot_count(&self) -> usize {
        self.green.arena.node_slots(self.green.node).len()
    }

    #[inline]
    pub fn slot(&self, idx: usize) -> TaggedSlot {
        self.green
            .arena
            .node_slots(self.green.node)
            .get(idx)
            .copied()
            .unwrap_or_else(TaggedSlot::empty)
    }

    fn slot_offset<'a, 's: 'a>(
        &'a self,
        idx: usize,
        static_text: impl Fn(u16) -> Option<&'s str> + Copy,
    ) -> TextSize {
        let slots = self.green.arena.node_slots(self.green.node);
        let mut off = self.offset.0;
        for s in slots.iter().take(idx) {
            match s.decode() {
                DecodedSlot::Empty
                | DecodedSlot::MissingRequired
                | DecodedSlot::BoundaryStub(_) => {}
                DecodedSlot::LocalNode(n) => {
                    off += self.green.arena.nodes[n as usize].text_len;
                }
                DecodedSlot::LocalToken(t) => {
                    off += self.green.arena.token_byte_len(t, static_text).0;
                }
                DecodedSlot::External(e) => {
                    off += self.green.arena.externals[e as usize].text_len().0;
                }
            }
        }
        TextSize(off)
    }

    pub fn child_at_slot<'a, 's: 'a>(
        &'a self,
        idx: usize,
        static_text: impl Fn(u16) -> Option<&'s str> + Copy,
    ) -> Option<SyntaxNode> {
        let slot = self.slot(idx);
        let green = match slot.decode() {
            DecodedSlot::LocalNode(n) => GreenSubtree {
                arena: Arc::clone(&self.green.arena),
                node: lignin_base::NodeId(n),
            },
            DecodedSlot::External(e) => self.green.arena.externals[e as usize].clone(),
            _ => return None,
        };
        let off = self.slot_offset(idx, static_text);
        Some(SyntaxNode::new_child(green, off, self.clone(), idx))
    }

    pub fn token_at_slot<'a, 's: 'a>(
        &'a self,
        idx: usize,
        static_text: impl Fn(u16) -> Option<&'s str> + Copy,
    ) -> Option<SyntaxToken> {
        match self.slot(idx).decode() {
            DecodedSlot::LocalToken(tok_idx) => {
                let off = self.slot_offset(idx, static_text);
                Some(SyntaxToken {
                    tok_idx,
                    offset: off,
                    slot_index: idx,
                    parent: self.clone(),
                })
            }
            _ => None,
        }
    }

    pub fn children(&self, static_text: fn(u16) -> Option<&'static str>) -> Vec<SyntaxNode> {
        let slots = self.green.arena.node_slots(self.green.node);
        let mut out = Vec::new();
        let mut off = self.offset.0;
        for (idx, s) in slots.iter().enumerate() {
            match s.decode() {
                DecodedSlot::Empty
                | DecodedSlot::MissingRequired
                | DecodedSlot::BoundaryStub(_) => {}
                DecodedSlot::LocalNode(n) => {
                    let g = GreenSubtree {
                        arena: Arc::clone(&self.green.arena),
                        node: lignin_base::NodeId(n),
                    };
                    let len = g.text_len().0;
                    out.push(SyntaxNode::new_child(g, TextSize(off), self.clone(), idx));
                    off += len;
                }
                DecodedSlot::LocalToken(t) => {
                    off += self.green.arena.token_byte_len(t, static_text).0;
                }
                DecodedSlot::External(e) => {
                    let g = self.green.arena.externals[e as usize].clone();
                    let len = g.text_len().0;
                    out.push(SyntaxNode::new_child(g, TextSize(off), self.clone(), idx));
                    off += len;
                }
            }
        }
        out
    }

    /// Return elements behind grammar wrappers such as a parenthesized argument list.
    pub fn list_elements(&self, static_text: fn(u16) -> Option<&'static str>) -> Vec<SyntaxNode> {
        let mut current = self.clone();
        loop {
            let children = current.children(static_text);
            if current.header().is_list() || children.len() != 1 {
                return children;
            }
            current = children.into_iter().next().unwrap();
        }
    }

    /// A named field can be a choice of an identifier and other name forms.
    /// Project a borrowed name only when the chosen form contains a single token.
    pub fn name_at_slot(
        &self,
        slot: usize,
        static_text: fn(u16) -> Option<&'static str>,
    ) -> Option<&str> {
        let token = self.single_token(self.slot(slot))?;
        Some(self.green.arena.token_str(token, static_text))
    }

    fn single_token(&self, mut slot: TaggedSlot) -> Option<u32> {
        loop {
            match slot.decode() {
                DecodedSlot::LocalToken(token) => return Some(token),
                DecodedSlot::LocalNode(node) => {
                    let mut children = self
                        .green
                        .arena
                        .node_slots(lignin_base::NodeId(node))
                        .iter()
                        .filter(|s| !matches!(s.decode(), DecodedSlot::Empty));
                    slot = *children.next()?;
                    if children.next().is_some() {
                        return None;
                    }
                }
                _ => return None,
            }
        }
    }

    /// The identifier following a member-access punctuation token lives in the postfix node.
    pub fn member_at_slot(
        &self,
        slot: usize,
        static_text: fn(u16) -> Option<&'static str>,
    ) -> Option<&str> {
        let arena = &self.green.arena;
        let token = match self.slot(slot).decode() {
            DecodedSlot::LocalToken(t) => t,
            DecodedSlot::LocalNode(n) => arena
                .node_slots(lignin_base::NodeId(n))
                .iter()
                .rev()
                .find_map(|s| match s.decode() {
                    DecodedSlot::LocalToken(t) if arena.tokens[t as usize].has_dynamic_text() => {
                        Some(t)
                    }
                    // A choice of tokens is represented by a one-token node.
                    // This also admits a static keyword used as a property name.
                    DecodedSlot::LocalNode(_) => self.single_token(*s),
                    _ => None,
                })?,
            _ => return None,
        };
        Some(arena.token_str(token, static_text))
    }

    pub fn children_with_tokens(
        &self,
        static_text: fn(u16) -> Option<&'static str>,
    ) -> Vec<SyntaxElement> {
        let slots = self.green.arena.node_slots(self.green.node);
        let mut out = Vec::new();
        let mut off = self.offset.0;
        for (idx, s) in slots.iter().enumerate() {
            match s.decode() {
                DecodedSlot::Empty
                | DecodedSlot::MissingRequired
                | DecodedSlot::BoundaryStub(_) => {}
                DecodedSlot::LocalNode(n) => {
                    let g = GreenSubtree {
                        arena: Arc::clone(&self.green.arena),
                        node: lignin_base::NodeId(n),
                    };
                    let len = g.text_len().0;
                    out.push(SyntaxElement::Node(SyntaxNode::new_child(
                        g,
                        TextSize(off),
                        self.clone(),
                        idx,
                    )));
                    off += len;
                }
                DecodedSlot::LocalToken(t) => {
                    let len = self.green.arena.token_byte_len(t, static_text).0;
                    out.push(SyntaxElement::Token(SyntaxToken {
                        tok_idx: t,
                        offset: TextSize(off),
                        slot_index: idx,
                        parent: self.clone(),
                    }));
                    off += len;
                }
                DecodedSlot::External(e) => {
                    let g = self.green.arena.externals[e as usize].clone();
                    let len = g.text_len().0;
                    out.push(SyntaxElement::Node(SyntaxNode::new_child(
                        g,
                        TextSize(off),
                        self.clone(),
                        idx,
                    )));
                    off += len;
                }
            }
        }
        out
    }

    pub fn text(&self, static_text: fn(u16) -> Option<&'static str>) -> String {
        self.green.text(static_text)
    }
}

impl PartialEq for SyntaxToken {
    fn eq(&self, other: &Self) -> bool {
        self.arena().structural_digest == other.arena().structural_digest
            && self.tok_idx == other.tok_idx
            && self.offset == other.offset
            && self.kind() == other.kind()
    }
}

impl Eq for SyntaxToken {}

impl core::hash::Hash for SyntaxToken {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.arena().structural_digest.hash(state);
        self.tok_idx.hash(state);
        self.offset.hash(state);
        self.kind().hash(state);
    }
}

impl SyntaxToken {
    #[inline]
    fn arena(&self) -> &GreenArena {
        &self.parent.green.arena
    }

    #[inline]
    pub fn kind(&self) -> u16 {
        self.arena().tokens[self.tok_idx as usize].kind()
    }

    #[inline]
    pub fn is_virtual(&self) -> bool {
        self.arena().tokens[self.tok_idx as usize].is_virtual()
    }

    #[inline]
    pub fn text<'a, 's: 'a>(&'a self, static_text: impl Fn(u16) -> Option<&'s str>) -> &'a str {
        self.arena().token_str(self.tok_idx, static_text)
    }

    #[inline]
    pub fn text_range(&self, static_text: fn(u16) -> Option<&'static str>) -> TextRange {
        let len = self.arena().token_byte_len(self.tok_idx, static_text);
        TextRange::new(self.offset, self.offset + len)
    }

    /// Returns the token's byte range excluding leading and trailing trivia.
    #[inline]
    pub fn token_text_range(&self, static_text: fn(u16) -> Option<&'static str>) -> TextRange {
        let (lead, _) = self.arena().split_token_trivia(self.tok_idx);
        let mut start = self.offset.0;
        for i in lead {
            start += self.arena().trivia_str(i).len() as u32;
        }
        let len = self.text(static_text).len() as u32;
        TextRange::new(TextSize(start), TextSize(start + len))
    }

    #[inline]
    pub fn parent(&self) -> &SyntaxNode {
        &self.parent
    }

    /// The grammar slot in the parent, including any preceding empty slots.
    #[inline]
    pub fn parent_slot_index(&self) -> usize {
        self.slot_index
    }

    /// Trivia before the token, in source order with absolute UTF-8 byte ranges.
    pub fn leading_trivia(&self) -> impl Iterator<Item = (TriviaKind, TextRange)> + '_ {
        let (leading, _) = self.arena().split_token_trivia(self.tok_idx);
        self.trivia(leading, self.offset)
    }

    /// Trivia following the token, in source order with absolute UTF-8 byte ranges.
    pub fn trailing_trivia(
        &self,
        static_text: fn(u16) -> Option<&'static str>,
    ) -> impl Iterator<Item = (TriviaKind, TextRange)> + '_ {
        let (_, trailing) = self.arena().split_token_trivia(self.tok_idx);
        self.trivia(trailing, self.token_text_range(static_text).end)
    }

    fn trivia(
        &self,
        indices: core::ops::Range<usize>,
        mut offset: TextSize,
    ) -> impl Iterator<Item = (TriviaKind, TextRange)> + '_ {
        let arena = self.arena();
        indices.map(move |i| {
            let start = offset;
            offset = offset + TextSize(arena.trivia_str(i).len() as u32);
            (
                TriviaKind::from_u8(arena.trivia[i].kind()),
                TextRange::new(start, offset),
            )
        })
    }
}
