use std::sync::Arc;

use bytemuck::{NoUninit, cast_slice};
use lignin_base::{BoundaryId, NodeId, RuleId, StructuralDigest128, TextSize};

/// Structural flags in the low eight bits of `NodeHeader::flags`.
pub struct NodeFlags;
impl NodeFlags {
    pub const HAS_ERROR: u16 = 1 << 0;
    pub const IS_INCOMPLETE: u16 = 1 << 1;
    pub const IS_LIST: u16 = 1 << 2;
    pub const IS_BOGUS: u16 = 1 << 3;
    pub const LOW_MASK: u16 = 0x00FF;
}

/// Token flags stored in bits `12..16` of `TokenData`.
pub struct TokenFlags;
impl TokenFlags {
    pub const IS_VIRTUAL: u8 = 1 << 0;
    pub const HAS_DYNAMIC_TEXT: u8 = 1 << 1;
}

/// Trivia kind stored in bits `29..32` of `TriviaData`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TriviaKind {
    Space = 0,
    Newline = 1,
    LineComment = 2,
    BlockComment = 3,
    BackslashCont = 4,
    Shebang = 5,
    Reserved0 = 6,
    Reserved1 = 7,
}

impl TriviaKind {
    #[inline]
    pub const fn from_u8(v: u8) -> Self {
        match v & 0x7 {
            0 => Self::Space,
            1 => Self::Newline,
            2 => Self::LineComment,
            3 => Self::BlockComment,
            4 => Self::BackslashCont,
            5 => Self::Shebang,
            6 => Self::Reserved0,
            _ => Self::Reserved1,
        }
    }
}

/// A 12-byte node header. The slot range starts at the preceding node's `slots_end`, or zero for
/// the first node.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, NoUninit)]
pub struct NodeHeader {
    pub kind: u16,
    /// The low byte holds structural flags and the high byte holds `ctx_hazard_mask`.
    pub flags: u16,
    pub text_len: u32,
    pub slots_end: u32,
}

impl NodeHeader {
    #[inline]
    pub const fn new(
        kind: u16,
        low_flags: u8,
        ctx_hazard_mask: u8,
        text_len: u32,
        slots_end: u32,
    ) -> Self {
        Self {
            kind,
            flags: (low_flags as u16) | ((ctx_hazard_mask as u16) << 8),
            text_len,
            slots_end,
        }
    }

    #[inline]
    pub const fn ctx_hazard_mask(self) -> u8 {
        (self.flags >> 8) as u8
    }

    #[inline]
    pub const fn has_error(self) -> bool {
        (self.flags & NodeFlags::HAS_ERROR) != 0
    }

    #[inline]
    pub const fn is_incomplete(self) -> bool {
        (self.flags & NodeFlags::IS_INCOMPLETE) != 0
    }

    #[inline]
    pub const fn is_list(self) -> bool {
        (self.flags & NodeFlags::IS_LIST) != 0
    }

    #[inline]
    pub const fn is_bogus(self) -> bool {
        (self.flags & NodeFlags::IS_BOGUS) != 0
    }
}

/// A 32-bit slot with a three-bit tag above a 29-bit index.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, NoUninit)]
pub struct TaggedSlot(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DecodedSlot {
    Empty,
    MissingRequired,
    LocalNode(u32),
    LocalToken(u32),
    External(u32),
    BoundaryStub(u32),
}

impl TaggedSlot {
    pub const TAG_EMPTY: u32 = 0;
    pub const TAG_MISSING_REQUIRED: u32 = 1;
    pub const TAG_LOCAL_NODE: u32 = 2;
    pub const TAG_LOCAL_TOKEN: u32 = 3;
    pub const TAG_EXTERNAL: u32 = 4;
    pub const TAG_BOUNDARY_STUB: u32 = 5;
    pub const INDEX_MASK: u32 = (1 << 29) - 1;

    #[inline]
    pub const fn empty() -> Self {
        Self(Self::TAG_EMPTY << 29)
    }

    #[inline]
    pub const fn missing_required() -> Self {
        Self(Self::TAG_MISSING_REQUIRED << 29)
    }

    #[inline]
    pub const fn local_node(idx: u32) -> Self {
        assert!(idx <= Self::INDEX_MASK);
        Self((Self::TAG_LOCAL_NODE << 29) | idx)
    }

    #[inline]
    pub const fn local_token(idx: u32) -> Self {
        assert!(idx <= Self::INDEX_MASK);
        Self((Self::TAG_LOCAL_TOKEN << 29) | idx)
    }

    #[inline]
    pub const fn external(idx: u32) -> Self {
        assert!(idx <= Self::INDEX_MASK);
        Self((Self::TAG_EXTERNAL << 29) | idx)
    }

    #[inline]
    pub const fn boundary_stub(idx: u32) -> Self {
        assert!(idx <= Self::INDEX_MASK);
        Self((Self::TAG_BOUNDARY_STUB << 29) | idx)
    }

    #[inline]
    pub const fn tag(self) -> u32 {
        self.0 >> 29
    }

    #[inline]
    pub const fn index(self) -> u32 {
        self.0 & Self::INDEX_MASK
    }

    #[inline]
    pub const fn decode(self) -> DecodedSlot {
        let idx = self.index();
        match self.tag() {
            Self::TAG_EMPTY => DecodedSlot::Empty,
            Self::TAG_MISSING_REQUIRED => DecodedSlot::MissingRequired,
            Self::TAG_LOCAL_NODE => DecodedSlot::LocalNode(idx),
            Self::TAG_LOCAL_TOKEN => DecodedSlot::LocalToken(idx),
            Self::TAG_EXTERNAL => DecodedSlot::External(idx),
            Self::TAG_BOUNDARY_STUB => DecodedSlot::BoundaryStub(idx),
            _ => DecodedSlot::Empty,
        }
    }
}

/// Eight bytes of token metadata with independent end offsets for text and trivia.
///
/// - Bits `0..12` store the syntax kind.
/// - Bits `12..16` store the token flags.
/// - Bits `16..40` store `token_text_end`.
/// - Bits `40..64` store `trivia_end`.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, NoUninit)]
pub struct TokenData(pub u64);

impl TokenData {
    pub const MAX_ARENA_TOKEN_TEXT: usize = (1 << 24) - 1;
    pub const MAX_ARENA_TRIVIA_COUNT: usize = (1 << 24) - 1;

    #[inline]
    pub const fn new(kind: u16, flags: u8, token_text_end: u32, trivia_end: u32) -> Self {
        assert!(kind <= 0x0FFF);
        assert!(flags <= 0x0F);
        assert!((token_text_end as usize) <= Self::MAX_ARENA_TOKEN_TEXT);
        assert!((trivia_end as usize) <= Self::MAX_ARENA_TRIVIA_COUNT);
        Self(
            (kind as u64)
                | ((flags as u64) << 12)
                | ((token_text_end as u64) << 16)
                | ((trivia_end as u64) << 40),
        )
    }

    #[inline]
    pub const fn kind(self) -> u16 {
        (self.0 & 0x0FFF) as u16
    }

    #[inline]
    pub const fn flags(self) -> u8 {
        ((self.0 >> 12) & 0x0F) as u8
    }

    #[inline]
    pub const fn is_virtual(self) -> bool {
        (self.flags() & TokenFlags::IS_VIRTUAL) != 0
    }

    #[inline]
    pub const fn has_dynamic_text(self) -> bool {
        (self.flags() & TokenFlags::HAS_DYNAMIC_TEXT) != 0
    }

    #[inline]
    pub const fn token_text_end(self) -> u32 {
        ((self.0 >> 16) & 0x00FF_FFFF) as u32
    }

    #[inline]
    pub const fn trivia_end(self) -> u32 {
        (self.0 >> 40) as u32
    }
}

/// Four bytes of trivia metadata. Bits `0..28` store `trivia_text_end`, bit 28 marks trailing
/// trivia and bits `29..32` store the trivia kind.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, NoUninit)]
pub struct TriviaData(pub u32);

impl TriviaData {
    pub const MAX_ARENA_TRIVIA_TEXT: usize = (1 << 28) - 1;

    #[inline]
    pub const fn new(kind: TriviaKind, is_trailing: bool, trivia_text_end: u32) -> Self {
        assert!((trivia_text_end as usize) <= Self::MAX_ARENA_TRIVIA_TEXT);
        let trailing_bit = if is_trailing { 1u32 << 28 } else { 0 };
        Self(((kind as u32) << 29) | trailing_bit | trivia_text_end)
    }

    #[inline]
    pub const fn kind(self) -> u8 {
        (self.0 >> 29) as u8
    }

    #[inline]
    pub const fn is_trailing(self) -> bool {
        ((self.0 >> 28) & 1) != 0
    }

    #[inline]
    pub const fn trivia_text_end(self) -> u32 {
        self.0 & 0x0FFF_FFFF
    }
}

/// A placeholder for an erased boundary. Omitting the body's byte length and content hash keeps
/// the skeleton stable across edits to the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BoundaryStubData {
    pub boundary_id: BoundaryId,
    pub rule_id: RuleId,
}

/// Immutable green tree stored in contiguous arrays.
#[derive(Clone, Debug)]
pub struct GreenArena {
    pub structural_digest: StructuralDigest128,
    pub nodes: Box<[NodeHeader]>,
    pub slots: Box<[TaggedSlot]>,
    pub tokens: Box<[TokenData]>,
    pub trivia: Box<[TriviaData]>,
    pub token_text: Box<str>,
    pub trivia_text: Box<str>,
    pub externals: Box<[GreenSubtree]>,
    pub boundary_stubs: Box<[BoundaryStubData]>,
}

/// A `'static + Send + Sync` subtree handle. It occupies 16 bytes on 64-bit targets and eight
/// bytes on 32-bit targets.
#[derive(Clone, Debug)]
pub struct GreenSubtree {
    pub arena: Arc<GreenArena>,
    pub node: NodeId,
}

const _: () = assert!(core::mem::size_of::<NodeHeader>() == 12);
const _: () = assert!(core::mem::size_of::<TaggedSlot>() == 4);
const _: () = assert!(core::mem::size_of::<TokenData>() == 8);
const _: () = assert!(core::mem::size_of::<TriviaData>() == 4);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<GreenSubtree>() == 16);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(core::mem::size_of::<GreenSubtree>() == 8);

/// Hashes the arena's flat arrays with `bytemuck::cast_slice` and BLAKE3-128, then combines
/// external subtree digests and boundary stubs into a Merkle digest.
pub fn compute_structural_digest(
    nodes: &[NodeHeader],
    slots: &[TaggedSlot],
    tokens: &[TokenData],
    trivia: &[TriviaData],
    token_text: &str,
    trivia_text: &str,
    externals: &[GreenSubtree],
    boundary_stubs: &[BoundaryStubData],
) -> StructuralDigest128 {
    finish_arena_digest(
        write_local(nodes, slots, tokens, trivia, token_text, trivia_text),
        externals,
        boundary_stubs,
    )
}

// Feed adjacent fields to BLAKE3 in large, aligned batches. A single
// scratch buffer bounds extra space even when an arena spans megabytes.
struct DigestWriter {
    state: blake3::Hasher,
    pending: Vec<u8>,
}

impl DigestWriter {
    fn new(state: blake3::Hasher, size: usize) -> Self {
        let capacity = if size < 1024 {
            0
        } else {
            size.min(32 * 1024).next_power_of_two()
        };
        Self {
            state,
            pending: Vec::with_capacity(capacity),
        }
    }

    #[inline]
    fn update(&mut self, mut bytes: &[u8]) {
        let batch = self.pending.capacity();
        if batch == 0 {
            self.state.update(bytes);
            return;
        }
        let room = batch - self.pending.len();
        if bytes.len() >= room {
            self.pending.extend_from_slice(&bytes[..room]);
            self.state.update(&self.pending);
            self.pending.clear();
            bytes = &bytes[room..];
            if bytes.len() >= batch {
                let whole = bytes.len() / batch * batch;
                self.state.update(&bytes[..whole]);
                bytes = &bytes[whole..];
            }
        }
        self.pending.extend_from_slice(bytes);
    }

    fn finish(mut self) -> blake3::Hasher {
        if !self.pending.is_empty() {
            self.state.update(&self.pending);
        }
        self.state
    }
}

fn write_local(
    nodes: &[NodeHeader],
    slots: &[TaggedSlot],
    tokens: &[TokenData],
    trivia: &[TriviaData],
    token_text: &str,
    trivia_text: &str,
) -> DigestWriter {
    let bytes = size_of_val(nodes)
        + size_of_val(slots)
        + size_of_val(tokens)
        + size_of_val(trivia)
        + token_text.len()
        + trivia_text.len();
    let mut h = DigestWriter::new(blake3::Hasher::new(), bytes);
    h.update(b"lignin.green.v1\0");
    h.update(&(nodes.len() as u64).to_le_bytes());
    h.update(cast_slice(nodes));
    h.update(b"\x01");
    h.update(&(slots.len() as u64).to_le_bytes());
    h.update(cast_slice(slots));
    h.update(b"\x02");
    h.update(&(tokens.len() as u64).to_le_bytes());
    h.update(cast_slice(tokens));
    h.update(b"\x03");
    h.update(&(trivia.len() as u64).to_le_bytes());
    h.update(cast_slice(trivia));
    h.update(b"\x04");
    h.update(&(token_text.len() as u64).to_le_bytes());
    h.update(token_text.as_bytes());
    h.update(b"\x05");
    h.update(&(trivia_text.len() as u64).to_le_bytes());
    h.update(trivia_text.as_bytes());
    h.update(b"\x06");
    h
}

fn finish_arena_digest(
    mut h: DigestWriter,
    externals: &[GreenSubtree],
    boundary_stubs: &[BoundaryStubData],
) -> StructuralDigest128 {
    h.update(&(externals.len() as u64).to_le_bytes());
    for ext in externals {
        h.update(&ext.arena.structural_digest.0);
        h.update(&ext.node.0.to_le_bytes());
    }
    h.update(b"\x07");
    h.update(&(boundary_stubs.len() as u64).to_le_bytes());
    for stub in boundary_stubs {
        h.update(b"STUB");
        h.update(&stub.boundary_id.0.to_le_bytes());
        h.update(&stub.rule_id.0.to_le_bytes());
    }
    let out = h.finish().finalize();
    let mut digest = [0u8; 16];
    digest.copy_from_slice(&out.as_bytes()[..16]);
    StructuralDigest128(digest)
}

impl GreenArena {
    /// Only a leaf replacement has a reusable prefix. Full and list parses
    /// keep the local arrays and references in one uninterrupted batch.
    pub(crate) fn local_digest_state(&self) -> blake3::Hasher {
        write_local(
            &self.nodes,
            &self.slots,
            &self.tokens,
            &self.trivia,
            &self.token_text,
            &self.trivia_text,
        )
        .finish()
    }

    pub(crate) fn finish_cached_digest(&self, state: blake3::Hasher) -> StructuralDigest128 {
        let bytes = self.externals.len() * 20 + self.boundary_stubs.len() * 14;
        finish_arena_digest(
            DigestWriter::new(state, bytes),
            &self.externals,
            &self.boundary_stubs,
        )
    }

    /// Estimates local storage and overhead. External handles account for their own subtrees.
    pub fn allocated_bytes(&self) -> usize {
        let slices = [
            size_of_val(&*self.nodes),
            size_of_val(&*self.slots),
            size_of_val(&*self.tokens),
            size_of_val(&*self.trivia),
            self.token_text.len(),
            self.trivia_text.len(),
            size_of_val(&*self.externals),
            size_of_val(&*self.boundary_stubs),
        ];
        size_of::<Self>()
            + 4 * size_of::<usize>()
            + slices
                .into_iter()
                .filter(|n| *n != 0)
                .map(|n| n + 2 * size_of::<usize>())
                .sum::<usize>()
    }

    #[inline]
    pub fn node_slots_range(&self, node: NodeId) -> core::ops::Range<usize> {
        let idx = node.0 as usize;
        let start = if idx == 0 {
            0
        } else {
            self.nodes[idx - 1].slots_end as usize
        };
        let end = self.nodes[idx].slots_end as usize;
        start..end
    }

    #[inline]
    pub fn node_slots(&self, node: NodeId) -> &[TaggedSlot] {
        let r = self.node_slots_range(node);
        &self.slots[r]
    }

    #[inline]
    pub fn token_text_range(&self, tok_idx: u32) -> core::ops::Range<usize> {
        let idx = tok_idx as usize;
        let start = if idx == 0 {
            0
        } else {
            self.tokens[idx - 1].token_text_end() as usize
        };
        let end = self.tokens[idx].token_text_end() as usize;
        start..end
    }

    #[inline]
    pub fn token_str<'a, 's: 'a, F>(&'a self, tok_idx: u32, static_text: F) -> &'a str
    where
        F: Fn(u16) -> Option<&'s str>,
    {
        let tok = self.tokens[tok_idx as usize];
        if tok.is_virtual() {
            return "";
        }
        if tok.has_dynamic_text() {
            let r = self.token_text_range(tok_idx);
            &self.token_text[r]
        } else {
            static_text(tok.kind()).unwrap_or("")
        }
    }

    #[inline]
    pub fn token_trivia_range(&self, tok_idx: u32) -> core::ops::Range<usize> {
        let idx = tok_idx as usize;
        let start = if idx == 0 {
            0
        } else {
            self.tokens[idx - 1].trivia_end() as usize
        };
        let end = self.tokens[idx].trivia_end() as usize;
        start..end
    }

    /// Returns `(leading_trivia_range, trailing_trivia_range)`.
    #[inline]
    pub fn split_token_trivia(
        &self,
        tok_idx: u32,
    ) -> (core::ops::Range<usize>, core::ops::Range<usize>) {
        let r = self.token_trivia_range(tok_idx);
        let slice = &self.trivia[r.clone()];
        let split = slice.partition_point(|t| !t.is_trailing());
        let mid = r.start + split;
        (r.start..mid, mid..r.end)
    }

    #[inline]
    pub fn trivia_str(&self, trivia_idx: usize) -> &str {
        let start = if trivia_idx == 0 {
            0
        } else {
            self.trivia[trivia_idx - 1].trivia_text_end() as usize
        };
        let end = self.trivia[trivia_idx].trivia_text_end() as usize;
        &self.trivia_text[start..end]
    }

    pub fn token_byte_len<'a, 's: 'a, F>(&'a self, tok_idx: u32, static_text: F) -> TextSize
    where
        F: Fn(u16) -> Option<&'s str>,
    {
        let (lead, trail) = self.split_token_trivia(tok_idx);
        let mut len = self.token_str(tok_idx, static_text).len();
        for i in lead {
            len += self.trivia_str(i).len();
        }
        for i in trail {
            len += self.trivia_str(i).len();
        }
        TextSize(len as u32)
    }

    pub fn write_node_text<'a, 's: 'a, F>(&'a self, node: NodeId, out: &mut String, static_text: &F)
    where
        F: Fn(u16) -> Option<&'s str>,
    {
        for slot in self.node_slots(node) {
            match slot.decode() {
                DecodedSlot::Empty
                | DecodedSlot::MissingRequired
                | DecodedSlot::BoundaryStub(_) => {}
                DecodedSlot::LocalNode(child_id) => {
                    self.write_node_text(NodeId(child_id), out, static_text);
                }
                DecodedSlot::LocalToken(tok_idx) => {
                    let (lead, trail) = self.split_token_trivia(tok_idx);
                    for i in lead {
                        out.push_str(self.trivia_str(i));
                    }
                    out.push_str(self.token_str(tok_idx, static_text));
                    for i in trail {
                        out.push_str(self.trivia_str(i));
                    }
                }
                DecodedSlot::External(ext_idx) => {
                    let ext = &self.externals[ext_idx as usize];
                    ext.arena.write_node_text(ext.node, out, static_text);
                }
            }
        }
    }
}

impl GreenSubtree {
    /// Build a skeleton with the same local tokens as this live tree.
    pub(crate) fn with_erased_bodies(
        &self,
        nodes: Box<[NodeHeader]>,
        slots: Box<[TaggedSlot]>,
        stubs: Box<[BoundaryStubData]>,
    ) -> Self {
        let arena = &self.arena;
        let digest = compute_structural_digest(
            &nodes,
            &slots,
            &arena.tokens,
            &arena.trivia,
            &arena.token_text,
            &arena.trivia_text,
            &[],
            &stubs,
        );
        Self {
            node: self.node,
            arena: Arc::new(GreenArena {
                structural_digest: digest,
                nodes,
                slots,
                tokens: arena.tokens.clone(),
                trivia: arena.trivia.clone(),
                token_text: arena.token_text.clone(),
                trivia_text: arena.trivia_text.clone(),
                externals: Box::new([]),
                boundary_stubs: stubs,
            }),
        }
    }
    #[inline]
    pub fn header(&self) -> NodeHeader {
        self.arena.nodes[self.node.0 as usize]
    }

    #[inline]
    pub fn kind(&self) -> u16 {
        self.header().kind
    }

    #[inline]
    pub fn text_len(&self) -> TextSize {
        TextSize(self.header().text_len)
    }

    pub fn text<'a, 's: 'a, F>(&'a self, static_text: F) -> String
    where
        F: Fn(u16) -> Option<&'s str>,
    {
        let mut s = String::with_capacity(self.header().text_len as usize);
        self.arena.write_node_text(self.node, &mut s, &static_text);
        s
    }

    pub fn write_text<'a, 's: 'a, F>(&'a self, out: &mut String, static_text: F)
    where
        F: Fn(u16) -> Option<&'s str>,
    {
        self.arena.write_node_text(self.node, out, &static_text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_batching_preserves_the_byte_stream() {
        let input = (0..160_000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        let mut reference = blake3::Hasher::new();
        reference.update(b"prefix").update(&input);
        for size in [0, 1023, 1024, 1025, input.len()] {
            for step in [37, 1024, 32767, 32768, 32769, input.len()] {
                let mut state = blake3::Hasher::new();
                state.update(b"prefix");
                let mut writer = DigestWriter::new(state, size);
                for part in input.chunks(step) {
                    writer.update(part);
                }
                assert_eq!(writer.finish().finalize(), reference.finalize());
            }
        }
    }
}
