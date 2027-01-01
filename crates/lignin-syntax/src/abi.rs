//! Parser runtime ABI with a flat event buffer, four scan cache entries and 24-byte checkpoints.

pub const MAX_PARSE_DEPTH: u32 = 512;
pub const MAX_LAYOUT_DEPTH: usize = 512;
pub const SCAN_CACHE_SLOTS: usize = 4;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EventTag {
    Start = 0,
    Finish = 1,
    Token = 2,
    VirtualAtToken = 3,
    VirtualBeforeTrivia = 4,
    Missing = 5,
    Empty = 6,
    Trivia = 7,
    Bogus = 8,
    Tombstone = 9,
    BoundaryEnter = 10,
    BoundaryExit = 11,
}

impl EventTag {
    #[inline]
    pub const fn from_u32(v: u32) -> Self {
        match v & 0xF {
            0 => Self::Start,
            1 => Self::Finish,
            2 => Self::Token,
            3 => Self::VirtualAtToken,
            4 => Self::VirtualBeforeTrivia,
            5 => Self::Missing,
            6 => Self::Empty,
            7 => Self::Trivia,
            8 => Self::Bogus,
            9 => Self::Tombstone,
            10 => Self::BoundaryEnter,
            _ => Self::BoundaryExit,
        }
    }
}

/// An eight-byte layout frame shared by the runtime stack and `ParseCheckpoint`.
///
/// `dual-tab8` measures columns at tab widths of 8 and 1.
/// `col-1` uses a tab width of 1 for both columns.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LayoutFrame {
    pub col_primary: u32,
    pub col_secondary: u32,
}

const _: () = assert!(core::mem::size_of::<LayoutFrame>() == 8);

impl LayoutFrame {
    #[inline]
    pub const fn pack(self) -> u64 {
        ((self.col_primary as u64) << 32) | (self.col_secondary as u64)
    }

    #[inline]
    pub const fn unpack(raw: u64) -> Self {
        Self {
            col_primary: (raw >> 32) as u32,
            col_secondary: raw as u32,
        }
    }
}

/// Bit masks stored in `ScanCacheEntry::layout_flags`.
pub struct LayoutFlags;
impl LayoutFlags {
    pub const HAS_PRECEDING_NEWLINE: u16 = 1 << 0;
    pub const IS_JOINT_WITH_PREV: u16 = 1 << 1;
    pub const IS_VIRTUAL_ASI: u16 = 1 << 2;
    pub const IS_EOF: u16 = 1 << 3;
}

/// A 32-byte scan result keyed by `(key_pos, key_mode, key_prev_kind)`. Adjacent lookahead
/// queries can reuse the result. A lexer mode change forces a fresh scan for the new mode.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanCacheEntry {
    pub key_pos: u32, // u32::MAX marks an empty entry.
    pub key_mode: u16,
    pub key_prev_kind: u16,
    pub token_kind: u16,
    pub layout_flags: u16,
    pub token_start: u32,  // Token start, or key_pos for an inserted semicolon.
    pub token_end: u32,    // Exclusive end and start of the next scan.
    pub indent_start: u32, // line_indent_range.start
    pub indent_len: u32,   // line_indent_range.len
    pub next_prev_kind: u16, // Value of prev_kind after consuming this token.
    pub _pad: u16,
}

const _: () = assert!(core::mem::size_of::<ScanCacheEntry>() == 32);

impl Default for ScanCacheEntry {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl ScanCacheEntry {
    pub const EMPTY: Self = Self {
        key_pos: u32::MAX,
        key_mode: 0,
        key_prev_kind: 0,
        token_kind: 0,
        layout_flags: 0,
        token_start: 0,
        token_end: 0,
        indent_start: 0,
        indent_len: 0,
        next_prev_kind: 0,
        _pad: 0,
    };

    #[inline]
    pub const fn matches(self, pos: u32, mode: u16, prev_kind: u16) -> bool {
        self.key_pos == pos && self.key_mode == mode && self.key_prev_kind == prev_kind
    }

    #[inline]
    pub const fn has_preceding_newline(self) -> bool {
        (self.layout_flags & LayoutFlags::HAS_PRECEDING_NEWLINE) != 0
    }

    #[inline]
    pub const fn is_joint_with_prev(self) -> bool {
        (self.layout_flags & LayoutFlags::IS_JOINT_WITH_PREV) != 0
    }

    #[inline]
    pub const fn is_virtual_asi(self) -> bool {
        (self.layout_flags & LayoutFlags::IS_VIRTUAL_ASI) != 0
    }

    #[inline]
    pub const fn is_eof(self) -> bool {
        (self.layout_flags & LayoutFlags::IS_EOF) != 0
    }
}

/// A 24-byte checkpoint for rolling back `(try ...)` without heap allocation. The `state_bits`
/// field packs three values.
///
/// - Bits `0..12` store `prev_kind`, matching `TokenData::kind`.
/// - Bits `12..22` store the layout stack length, including the maximum depth of 512.
/// - Bits `22..32` store `lex_mode` (up to 1023).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseCheckpoint {
    pub src_pos: u32,
    pub events_len: u32,
    pub diags_len: u32,
    pub state_bits: u32,
    /// A misaligned dedent can overwrite the top frame in place. Restoring the stack length alone
    /// would leave that change visible after rollback.
    pub saved_layout_top: LayoutFrame,
}

const _: () = assert!(core::mem::size_of::<ParseCheckpoint>() == 24);

impl ParseCheckpoint {
    #[inline]
    pub const fn pack_state(lex_mode: u16, layout_stack_len: u16, prev_kind: u16) -> u32 {
        assert!(prev_kind <= 0x0FFF);
        assert!(layout_stack_len <= 0x03FF);
        assert!(lex_mode <= 0x03FF);
        (prev_kind as u32) | ((layout_stack_len as u32) << 12) | ((lex_mode as u32) << 22)
    }

    #[inline]
    pub const fn prev_kind(self) -> u16 {
        (self.state_bits & 0x0FFF) as u16
    }

    #[inline]
    pub const fn layout_stack_len(self) -> u16 {
        ((self.state_bits >> 12) & 0x03FF) as u16
    }

    #[inline]
    pub const fn lex_mode(self) -> u16 {
        ((self.state_bits >> 22) & 0x03FF) as u16
    }
}

/// Speculative parses also need to restore the host's public diagnostics
/// and any boundary entries emitted by the abandoned alternative.
#[derive(Clone, Copy, Debug)]
pub struct BranchCheckpoint {
    parser: ParseCheckpoint,
    diagnostics: usize,
    boundaries: usize,
    reused: usize,
    data: crate::peg::DataMark,
    anchors: usize,
    recovery_depth: usize,
    depth_failures: usize,
    ctx_mask: u8,
    pub(crate) cut: bool,
}

impl BranchCheckpoint {
    pub fn new(rt: &HostRuntime, pos: usize, diagnostics: usize) -> Self {
        Self {
            parser: rt.checkpoint(pos),
            diagnostics,
            boundaries: rt.boundary_metas.len(),
            reused: rt.reused_boundaries.len(),
            data: rt.data_mark(),
            anchors: rt.pending_anchors.len(),
            recovery_depth: rt.recovery_stack.len(),
            depth_failures: rt.depth_failures,
            ctx_mask: rt.ctx_mask,
            cut: false,
        }
    }

    pub fn succeeded(self, rt: &HostRuntime, pos: usize, diagnostics: usize) -> bool {
        pos > self.parser.src_pos as usize
            && diagnostics == self.diagnostics
            && rt.diags.len() == self.parser.diags_len as usize
            && !rt.terminal_trap()
            && rt.depth_failures == self.depth_failures
            && rt
                .events
                .get(self.parser.events_len as usize..)
                .is_some_and(|events| {
                    !events.iter().any(|e| {
                        matches!(e.tag(), EventTag::Missing | EventTag::Bogus)
                            || (e.tag() == EventTag::Start
                                && e.extra & FlatEvent::EXTRA_ERRORS != 0)
                    })
                })
    }

    pub fn rollback(
        self,
        rt: &mut HostRuntime,
        diagnostics: &mut Vec<lignin_base::Diagnostic>,
    ) -> usize {
        diagnostics.truncate(self.diagnostics);
        rt.boundary_metas.truncate(self.boundaries);
        rt.reused_boundaries.truncate(self.reused);
        rt.ctx_mask = self.ctx_mask;
        rt.rewind_data(self.data);
        rt.recovery_stack.truncate(self.recovery_depth);
        rt.depth_failures = self.depth_failures;
        if self.depth_failures == 0 && rt.trap == Some(TrapCode::DepthExceeded) {
            rt.trap = None;
        }
        rt.rewind_anchors(self.anchors);
        rt.rollback(self.parser)
    }
}

/// A fixed-size, 16-byte parser event.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlatEvent {
    /// The upper four bits hold the `EventTag` and the lower 28 hold the kind or flags.
    pub tag_and_kind: u32,
    /// Token start, relative `forward_parent` offset, slot index or boundary `RuleId`.
    pub payload_a: u32,
    /// Token length, `threshold_col` for `VirtualBeforeTrivia` or diagnostic code.
    pub payload_b: u32,
    /// Event-specific flags, including layout and context hazards.
    pub extra: u32,
}

const _: () = assert!(core::mem::size_of::<FlatEvent>() == 16);

impl FlatEvent {
    pub const KIND_MASK: u32 = 0x0FFF_FFFF;
    pub const EXTRA_BAD_LHS: u32 = 1 << 18;
    pub const EXTRA_BAD_GROUP: u32 = 1 << 19;
    pub const EXTRA_BAD_HEADER: u32 = 1 << 20;
    pub const EXTRA_MISMATCH: u32 = 1 << 21;
    pub const EXTRA_BAD_BINDING: u32 = 1 << 22;
    pub const EXTRA_ERRORS: u32 = Self::EXTRA_BAD_LHS
        | Self::EXTRA_BAD_GROUP
        | Self::EXTRA_BAD_HEADER
        | Self::EXTRA_MISMATCH
        | Self::EXTRA_BAD_BINDING;
    pub const EXTRA_IS_LIST: u32 = 1 << 1;
    pub const EXTRA_HAS_DYNAMIC_TEXT: u32 = 1 << 2;
    pub const EXTRA_CTX_HAZARD_SHIFT: u32 = 8;

    #[inline]
    pub const fn new(tag: EventTag, kind: u32, payload_a: u32, payload_b: u32, extra: u32) -> Self {
        Self {
            tag_and_kind: ((tag as u32) << 28) | (kind & Self::KIND_MASK),
            payload_a,
            payload_b,
            extra,
        }
    }

    #[inline]
    pub const fn tag(self) -> EventTag {
        EventTag::from_u32(self.tag_and_kind >> 28)
    }

    #[inline]
    pub const fn kind(self) -> u32 {
        self.tag_and_kind & Self::KIND_MASK
    }

    #[inline]
    pub const fn is_list(self) -> bool {
        (self.extra & Self::EXTRA_IS_LIST) != 0
    }

    #[inline]
    pub const fn has_dynamic_text(self) -> bool {
        (self.extra & Self::EXTRA_HAS_DYNAMIC_TEXT) != 0
    }

    #[inline]
    pub const fn ctx_hazard_mask(self) -> u8 {
        ((self.extra >> Self::EXTRA_CTX_HAZARD_SHIFT) & 0xFF) as u8
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlatDiag {
    pub code: u32,
    pub offset: u32,
    pub len: u32,
    pub msg_id: u32,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrapCode {
    None = 0,
    DepthExceeded = 1,
    LayoutOverflow = 2,
    FuelExhausted = 3,
}

/// Flat runtime context shared by the parser backends.
#[repr(C)]
pub struct LirRuntimeCtx {
    pub src_ptr: *const u8,
    pub src_len: u32,
    pub src_pos: u32,
    pub events_ptr: *mut FlatEvent,
    pub events_len: u32,
    pub events_cap: u32,
    pub diags_ptr: *mut FlatDiag,
    pub diags_len: u32,
    pub diags_cap: u32,
    pub layout_stack_ptr: *mut LayoutFrame,
    pub layout_stack_len: u32,
    pub layout_stack_cap: u32, // MAX_LAYOUT_DEPTH = 512
    pub lex_mode: u16,
    pub prev_kind: u16,
    pub ctx_mask: u8,
    pub _pad: [u8; 3],
    pub scan_cache: [ScanCacheEntry; SCAN_CACHE_SLOTS],
    pub call_depth: u32, // MAX_PARSE_DEPTH = 512
    pub fuel_rem: u64,
    pub trap_code: u32,
}

/// Boundary metadata shared by all backends. `TreeSink` and Tier 1 reparsing need the full 64-bit
/// `BoundaryId` and both entry and exit states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundaryEventMeta {
    pub first_event: usize,
    pub boundary_id: lignin_base::BoundaryId,
    pub rule_id: lignin_base::RuleId,
    pub is_erased: bool,
    pub has_member_write: bool,
    pub is_single_line: bool,
    pub start_pos: u32,
    pub end_pos: u32,
    pub entry_state: crate::ast_id::ParseBoundaryState,
    pub exit_state: crate::ast_id::ParseBoundaryState,
    pub popped_col: Option<u32>,
    pub local_imports: Box<[crate::ast_id::RawImportSpec]>,
    /// Tier 2 index in `HostRuntime::reused_boundaries`, or `u32::MAX` for a fresh parse.
    pub reused_idx: u32,
}

/// Cover grammar opcodes use the upper four bits for the mode and the lower 12 for the target
/// `SyntaxKind`.
pub const RESHAPE_MODE_RETAG: u16 = 0;
pub const RESHAPE_MODE_PARAM_LIST: u16 = 1;
pub const RESHAPE_MODE_UNWRAP_COND: u16 = 2;

/// Reshapes a bounded range of events in place for a cover grammar.
#[inline]
pub fn reshape_events_slice(events: &mut [FlatEvent], start: usize, op_id: u16) {
    let mode = op_id >> 12;
    let target_kind = (op_id & 0x0FFF) as u32;
    if let Some(ev) = events.get_mut(start)
        && ev.tag() == EventTag::Start
    {
        let tag_bits = ev.tag_and_kind & !FlatEvent::KIND_MASK;
        ev.tag_and_kind = tag_bits | (target_kind & FlatEvent::KIND_MASK);
    } else {
        return;
    }
    match mode {
        RESHAPE_MODE_PARAM_LIST => {
            // Find matching Finish of `start` and mark direct child ParamItem slots uniformly
            let mut depth = 0usize;
            for ev in &mut events[start + 1..] {
                match ev.tag() {
                    EventTag::Start => {
                        if depth == 0 {
                            // Tag direct param entries with elevated param flag in extra bit 16
                            ev.extra |= 1 << 16;
                        }
                        depth += 1;
                    }
                    EventTag::Finish => {
                        if depth == 0 {
                            break;
                        }
                        depth -= 1;
                    }
                    _ => {}
                }
            }
        }
        RESHAPE_MODE_UNWRAP_COND => {
            // If `start` wraps a single redundant inner Start/Finish pair, tombstone the inner wrapper
            if let Some(inner_start_idx) = (start + 1..events.len()).find(|&i| {
                !matches!(
                    events[i].tag(),
                    EventTag::Trivia | EventTag::Tombstone | EventTag::Empty
                )
            }) && events[inner_start_idx].tag() == EventTag::Start
            {
                let mut depth = 1usize;
                let mut j = inner_start_idx + 1;
                while j < events.len() && depth > 0 {
                    match events[j].tag() {
                        EventTag::Start => depth += 1,
                        EventTag::Finish => depth -= 1,
                        _ => {}
                    }
                    if depth > 0 {
                        j += 1;
                    }
                }
                if depth == 0 && j + 1 < events.len() && events[j + 1].tag() == EventTag::Finish {
                    events[inner_start_idx] = FlatEvent::new(EventTag::Tombstone, 0, 0, 0, 0);
                    events[j] = FlatEvent::new(EventTag::Tombstone, 0, 0, 0, 0);
                }
            }
        }
        _ => {}
    }
}

/// Union these 512-bit recovery sets along the call stack for constant-time membership tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecoveryBitmap(pub [u64; 8]);

impl RecoveryBitmap {
    #[inline]
    pub fn insert(&mut self, kind: u16) {
        let idx = (kind as usize) >> 6;
        if idx < 8 {
            self.0[idx] |= 1u64 << (kind & 63);
        }
    }

    #[inline]
    pub fn union_with(&mut self, other: &Self) {
        for i in 0..8 {
            self.0[i] |= other.0[i];
        }
    }

    #[inline]
    pub fn contains(&self, kind: u16) -> bool {
        let idx = (kind as usize) >> 6;
        idx < 8 && (self.0[idx] & (1u64 << (kind & 63))) != 0
    }
}

type Anchor = (lignin_base::BoundaryId, u16, Vec<u8>);

/// Safe Rust host runtime that owns the event and diagnostic buffers, layout and recovery stacks,
/// scan cache, boundary metadata and fuel counter.
#[derive(Debug, Default)]
pub struct HostRuntime {
    pub(crate) branches: Vec<BranchCheckpoint>,
    pub(crate) anchor_counts: std::collections::BTreeMap<Anchor, u32>,
    pending_anchors: Vec<Anchor>,
    pub(crate) peg: Option<Box<crate::peg::State>>,
    pub events: Vec<FlatEvent>,
    pub diags: Vec<FlatDiag>,
    pub layout_stack: Vec<LayoutFrame>,
    pub lex_mode: u16,
    pub prev_kind: u16,
    pub ctx_mask: u8,
    pub scan_cache: [ScanCacheEntry; SCAN_CACHE_SLOTS],
    pub recovery_stack: Vec<RecoveryBitmap>,
    pub boundary_metas: Vec<BoundaryEventMeta>,
    pub reused_boundaries: Vec<crate::ast_id::BoundaryEntry>,
    pub call_depth: u32,
    pub fuel_rem: u64,
    pub trap: Option<TrapCode>,
    depth_failures: usize,
    first_depth_offset: u32,
}

impl HostRuntime {
    pub fn new() -> Self {
        Self {
            branches: Vec::new(),
            anchor_counts: std::collections::BTreeMap::new(),
            pending_anchors: Vec::new(),
            peg: None,
            events: Vec::with_capacity(256),
            diags: Vec::new(),
            layout_stack: Vec::new(),
            lex_mode: 0,
            prev_kind: 0,
            ctx_mask: 0,
            scan_cache: [ScanCacheEntry::EMPTY; SCAN_CACHE_SLOTS],
            recovery_stack: Vec::new(),
            boundary_metas: Vec::new(),
            reused_boundaries: Vec::new(),
            call_depth: 0,
            fuel_rem: u64::MAX,
            trap: None,
            depth_failures: 0,
            first_depth_offset: 0,
        }
    }

    /// Only speculative occurrences need undo records. Otherwise the key
    /// moves directly into the map without cloning the declaration bytes.
    pub fn next_boundary_id(
        &mut self,
        parent: lignin_base::BoundaryId,
        owner: u16,
        key: Vec<u8>,
    ) -> lignin_base::BoundaryId {
        let entry = self.anchor_counts.entry((parent, owner, key));
        if !self.branches.is_empty() {
            self.pending_anchors.push(entry.key().clone());
        }
        let occurrence = match &entry {
            std::collections::btree_map::Entry::Occupied(e) => *e.get(),
            std::collections::btree_map::Entry::Vacant(_) => 0,
        };
        let id = lignin_base::BoundaryId::compute(parent, owner, &entry.key().2, occurrence);
        *entry.or_default() += 1;
        id
    }

    fn rewind_anchors(&mut self, mark: usize) {
        while self.pending_anchors.len() > mark {
            let key = self.pending_anchors.pop().unwrap();
            let count = self.anchor_counts.get_mut(&key).unwrap();
            *count -= 1;
            if *count == 0 {
                self.anchor_counts.remove(&key);
            }
        }
    }

    /// The list splicer can preserve unnamed containers only if no child
    /// uses one as its parent.
    pub fn independent_anchors(&self, erased: impl Fn(u16) -> bool) -> bool {
        self.anchor_counts
            .iter()
            .all(|((parent, owner, _), &count)| {
                *parent == lignin_base::BoundaryId::ROOT && (count == 1 || !erased(*owner))
            })
    }

    pub(crate) fn release_branch(&mut self, id: usize) {
        self.branches.truncate(id);
        if self.branches.is_empty() {
            self.pending_anchors.clear();
        }
    }

    pub fn begin_branch(&mut self, pos: usize, diagnostics: usize) -> u32 {
        let id = self.branches.len() as u32;
        self.branches
            .push(BranchCheckpoint::new(self, pos, diagnostics));
        id
    }

    pub fn try_commit(&mut self, id: u32, pos: usize, diagnostics: usize) -> bool {
        if self
            .branches
            .get(id as usize)
            .is_some_and(|cp| cp.cut || cp.succeeded(self, pos, diagnostics))
        {
            self.release_branch(id as usize);
            true
        } else {
            false
        }
    }

    pub fn rollback_branch(
        &mut self,
        id: u32,
        diagnostics: &mut Vec<lignin_base::Diagnostic>,
    ) -> Option<usize> {
        let cp = *self.branches.get(id as usize)?;
        self.branches.truncate(id as usize);
        Some(cp.rollback(self, diagnostics))
    }

    pub fn with_fuel(mut self, fuel: u64) -> Self {
        self.fuel_rem = fuel;
        self
    }

    #[inline]
    pub fn clear_scan_cache(&mut self) {
        self.scan_cache = [ScanCacheEntry::EMPTY; SCAN_CACHE_SLOTS];
    }

    #[inline(always)]
    pub fn scan_cache_get(&self, pos: u32, mode: u16, prev_kind: u16) -> Option<ScanCacheEntry> {
        let slot = ((pos as usize).wrapping_mul(31) ^ (mode as usize) ^ (prev_kind as usize))
            & (SCAN_CACHE_SLOTS - 1);
        let e = self.scan_cache[slot];
        if e.matches(pos, mode, prev_kind) {
            return Some(e);
        }
        None
    }

    #[inline]
    pub fn scan_cache_put(&mut self, entry: ScanCacheEntry) {
        let slot = ((entry.key_pos as usize).wrapping_mul(31)
            ^ (entry.key_mode as usize)
            ^ (entry.key_prev_kind as usize))
            & (SCAN_CACHE_SLOTS - 1);
        self.scan_cache[slot] = entry;
    }

    #[inline]
    pub fn consume_fuel(&mut self, cost: u64) -> bool {
        if self.fuel_rem == u64::MAX {
            return true;
        }
        if self.fuel_rem < cost {
            self.fuel_rem = 0;
            self.trap = Some(TrapCode::FuelExhausted);
            return false;
        }
        self.fuel_rem -= cost;
        true
    }

    #[inline]
    pub fn snapshot_boundary_state(&self, pos: u32) -> crate::ast_id::ParseBoundaryState {
        crate::ast_id::ParseBoundaryState {
            requires_full_parse: self.has_local_state() || self.probed_past(pos),
            lex_mode: lignin_base::LexModeId(self.lex_mode),
            ctx_mask: self.ctx_mask,
            prev_kind: self.prev_kind,
            layout_stack: self.layout_stack.iter().copied().collect(),
        }
    }

    #[inline]
    pub fn enter_boundary(
        &mut self,
        boundary_id: lignin_base::BoundaryId,
        rule_id: lignin_base::RuleId,
        is_erased: bool,
        has_member_write: bool,
        start_pos: u32,
        entry_state: crate::ast_id::ParseBoundaryState,
    ) -> u32 {
        let meta_idx = self.boundary_metas.len() as u32;
        self.boundary_metas.push(BoundaryEventMeta {
            first_event: self.events.len() + 1,
            boundary_id,
            rule_id,
            is_erased,
            has_member_write,
            is_single_line: false,
            start_pos,
            end_pos: start_pos,
            exit_state: entry_state.clone(),
            entry_state,
            popped_col: None,
            local_imports: Box::new([]),
            reused_idx: u32::MAX,
        });
        self.events.push(FlatEvent::new(
            EventTag::BoundaryEnter,
            if is_erased { 1 } else { 0 },
            meta_idx,
            rule_id.0 as u32,
            0,
        ));
        meta_idx
    }

    #[inline]
    pub fn push_reused_boundary(
        &mut self,
        entry: crate::ast_id::BoundaryEntry,
        rule_id: lignin_base::RuleId,
        new_start: u32,
        new_end: u32,
    ) {
        let reused_idx = self.reused_boundaries.len() as u32;
        let bid = entry.id;
        let has_member_write = entry.has_member_write;
        let es = entry.entry_state.clone();
        let xs = entry.exit_state.clone();
        let popped_col = match entry.termination {
            crate::ast_id::BoundaryTermination::LayoutDedent { body_min_col } => Some(body_min_col),
            _ => None,
        };
        let is_single_line = matches!(
            entry.termination,
            crate::ast_id::BoundaryTermination::SingleLineSuite
        );
        let local_imports = entry.local_imports.clone();
        self.reused_boundaries.push(entry);
        let meta_idx = self.boundary_metas.len() as u32;
        self.boundary_metas.push(BoundaryEventMeta {
            first_event: self.events.len() + 1,
            boundary_id: bid,
            rule_id,
            is_erased: true,
            has_member_write,
            is_single_line,
            start_pos: new_start,
            end_pos: new_end,
            entry_state: es,
            exit_state: xs,
            popped_col,
            local_imports,
            reused_idx,
        });
        self.events.push(FlatEvent::new(
            EventTag::BoundaryEnter,
            1,
            meta_idx,
            rule_id.0 as u32,
            0,
        ));
        self.events
            .push(FlatEvent::new(EventTag::BoundaryExit, 0, meta_idx, 0, 0));
    }

    #[inline]
    pub fn collect_boundary_metadata<S: AsRef<str>>(
        &mut self,
        idx: u32,
        source: &str,
        end: usize,
        popped: Option<u32>,
        rules: &[lignin_base::BoundaryRule<S>],
    ) {
        let Some(meta) = self.boundary_metas.get_mut(idx as usize) else {
            return;
        };
        let slice = source.get(meta.start_pos as usize..end).unwrap_or("");
        meta.is_single_line = popped.is_none() && !slice.contains('\n');
        if meta.is_erased && !rules.is_empty() {
            (meta.has_member_write, meta.local_imports) =
                crate::scan_boundary_meta(source, &self.events[meta.first_event..], rules);
        }
    }

    pub fn exit_boundary(
        &mut self,
        meta_idx: u32,
        end_pos: u32,
        exit_state: crate::ast_id::ParseBoundaryState,
        popped_col: Option<u32>,
    ) {
        if let Some(m) = self.boundary_metas.get_mut(meta_idx as usize) {
            m.end_pos = end_pos;
            m.exit_state = exit_state;
            m.popped_col = popped_col;
        }
        self.events
            .push(FlatEvent::new(EventTag::BoundaryExit, 0, meta_idx, 0, 0));
    }

    #[inline]
    pub fn reshape_events(&mut self, start_marker: usize, op_id: u16) {
        reshape_events_slice(&mut self.events, start_marker, op_id);
    }

    #[inline]
    pub fn recovery_push(&mut self, kind: u16) {
        let mut bm = self.recovery_stack.last().copied().unwrap_or_default();
        bm.insert(kind);
        self.recovery_stack.push(bm);
    }

    #[inline]
    pub fn recovery_push_frame(&mut self, kinds: Vec<u16>) {
        let mut bm = self.recovery_stack.last().copied().unwrap_or_default();
        for k in kinds {
            bm.insert(k);
        }
        self.recovery_stack.push(bm);
    }

    #[inline]
    pub fn recovery_pop(&mut self) {
        self.recovery_stack.pop();
    }

    #[inline]
    pub fn recovery_contains(&self, kind: u16) -> bool {
        self.recovery_stack
            .last()
            .is_some_and(|bm| bm.contains(kind))
    }

    /// Running out of call frames fails the current invocation. After
    /// unwinding, the grammar can synchronize at a delimiter and recognize
    /// later declarations. Fuel and layout failure affect the entire parse.
    #[inline]
    pub(crate) fn terminal_trap(&self) -> bool {
        !matches!(self.trap, None | Some(TrapCode::DepthExceeded))
    }

    /// Common trap entry point for the numeric ParserLir ABI.
    pub fn raise_trap(&mut self, code: u32, pos: usize) {
        match code {
            1 => self.depth_exceeded(pos),
            2 => self.trap = Some(TrapCode::LayoutOverflow),
            3 => self.trap = Some(TrapCode::FuelExhausted),
            _ => self.trap = Some(TrapCode::None),
        }
    }

    pub(crate) fn depth_exceeded(&mut self, pos: usize) {
        if self.terminal_trap() {
            return;
        }
        if self.depth_failures == 0 {
            self.first_depth_offset = pos as u32;
        }
        self.depth_failures += 1;
        self.trap = Some(TrapCode::DepthExceeded);
    }

    pub(crate) fn trap_offset(&self, pos: usize) -> u32 {
        if self.trap == Some(TrapCode::DepthExceeded) && self.depth_failures != 0 {
            self.first_depth_offset
        } else {
            pos as u32
        }
    }

    /// A parser may have emitted further diagnostics after recovering from
    /// a failed call. Insert the trap at the original call site in that case.
    pub fn report_trap(&self, pos: usize, diagnostics: &mut Vec<lignin_base::Diagnostic>) {
        use lignin_base::{Diagnostic, DiagnosticCode, TextRange, TextSize};
        let Some(trap) = self.trap else { return };
        let code = match trap {
            TrapCode::DepthExceeded => DiagnosticCode::TRAP_DEPTH_EXCEEDED,
            TrapCode::LayoutOverflow => DiagnosticCode::TRAP_STACK_OVERFLOW,
            TrapCode::FuelExhausted => DiagnosticCode::TRAP_FUEL_EXHAUSTED,
            TrapCode::None => DiagnosticCode::PARSE_ERROR,
        };
        let at = TextSize(self.trap_offset(pos));
        let index = diagnostics
            .iter()
            .rposition(|d| d.range.start <= at)
            .map_or(0, |i| i + 1);
        diagnostics.insert(
            index,
            Diagnostic::error(code, "parser trap triggered", TextRange::empty(at)),
        );
    }

    #[inline]
    pub fn enter_call(&mut self, pos: usize) -> bool {
        if self.call_depth >= MAX_PARSE_DEPTH {
            self.depth_exceeded(pos);
            return false;
        }
        self.call_depth += 1;
        true
    }

    #[inline]
    pub fn exit_call(&mut self) {
        self.call_depth = self.call_depth.saturating_sub(1);
    }

    #[inline]
    pub fn layout_top(&self) -> LayoutFrame {
        self.layout_stack.last().copied().unwrap_or_default()
    }

    #[inline]
    pub fn layout_second(&self) -> LayoutFrame {
        let len = self.layout_stack.len();
        if len >= 2 {
            self.layout_stack[len - 2]
        } else {
            LayoutFrame::default()
        }
    }

    #[inline]
    pub fn layout_push(&mut self, frame: LayoutFrame) -> bool {
        if self.layout_stack.len() >= MAX_LAYOUT_DEPTH {
            self.trap = Some(TrapCode::LayoutOverflow);
            return false;
        }
        self.layout_stack.push(frame);
        true
    }

    #[inline]
    pub fn layout_pop(&mut self) -> Option<LayoutFrame> {
        self.layout_stack.pop()
    }

    #[inline]
    pub fn layout_set_top(&mut self, frame: LayoutFrame) {
        if let Some(last) = self.layout_stack.last_mut() {
            *last = frame;
        }
    }

    #[inline]
    pub fn start_node(&mut self, kind: u16, is_list: bool, ctx_hazard: u8) -> usize {
        let extra = (if is_list { FlatEvent::EXTRA_IS_LIST } else { 0 })
            | ((ctx_hazard as u32) << FlatEvent::EXTRA_CTX_HAZARD_SHIFT);
        let idx = self.events.len();
        self.events
            .push(FlatEvent::new(EventTag::Start, kind as u32, 0, 0, extra));
        idx
    }

    #[inline]
    pub fn finish_node(&mut self) {
        self.events
            .push(FlatEvent::new(EventTag::Finish, 0, 0, 0, 0));
    }

    /// Wraps the left operand in a Pratt expression by linking `marker` to a new parent through a
    /// relative `forward_parent` offset.
    #[inline]
    pub fn precede(&mut self, marker: usize, kind: u16) -> usize {
        let new_marker = self.start_node(kind, false, 0);
        let diff = (new_marker - marker) as u32;
        self.events[marker].payload_a = diff;
        new_marker
    }

    #[inline]
    pub fn push_token(&mut self, kind: u16, offset: u32, len: u32, dynamic_text: bool) {
        let extra = if dynamic_text {
            FlatEvent::EXTRA_HAS_DYNAMIC_TEXT
        } else {
            0
        };
        self.events.push(FlatEvent::new(
            EventTag::Token,
            kind as u32,
            offset,
            len,
            extra,
        ));
    }

    #[inline]
    pub fn push_virtual_at_token(&mut self, kind: u16) {
        self.events.push(FlatEvent::new(
            EventTag::VirtualAtToken,
            kind as u32,
            0,
            u32::MAX,
            0,
        ));
    }

    #[inline]
    pub fn push_virtual_before_trivia(&mut self, kind: u16, threshold_col: u32) {
        self.events.push(FlatEvent::new(
            EventTag::VirtualBeforeTrivia,
            kind as u32,
            0,
            threshold_col,
            0,
        ));
    }

    #[inline]
    pub fn push_trivia(&mut self, trivia_kind: u8, offset: u32, len: u32) {
        self.events.push(FlatEvent::new(
            EventTag::Trivia,
            trivia_kind as u32,
            offset,
            len,
            0,
        ));
    }

    /// A failed required rule still occupies a slot. Report the missing
    /// child to consumers that only inspect diagnostics, once per position.
    pub fn missing_child(&mut self, diagnostics: &mut Vec<lignin_base::Diagnostic>, at: u32) {
        use lignin_base::{Diagnostic, DiagnosticCode, TextRange, TextSize};
        self.push_missing();
        if !self.terminal_trap() && diagnostics.last().is_none_or(|d| d.range.start.0 != at) {
            diagnostics.push(Diagnostic::error(
                DiagnosticCode::PARSE_ERROR,
                "missing required syntax",
                TextRange::empty(TextSize(at)),
            ));
        }
    }

    #[inline]
    pub fn push_missing(&mut self) {
        self.events
            .push(FlatEvent::new(EventTag::Missing, 0, 0, 0, 0));
    }

    #[inline]
    pub fn push_empty(&mut self) {
        self.events
            .push(FlatEvent::new(EventTag::Empty, 0, 0, 0, 0));
    }

    #[inline]
    pub fn push_bogus(&mut self, offset: u32, len: u32) {
        self.events
            .push(FlatEvent::new(EventTag::Bogus, 0, offset, len, 0));
    }

    #[inline]
    pub fn push_diag(&mut self, code: u32, offset: u32, len: u32, msg_id: u32) {
        self.diags.push(FlatDiag {
            code,
            offset,
            len,
            msg_id,
        });
    }

    /// Saves 24 bytes, including the top layout frame that a dedent can overwrite.
    #[inline]
    pub fn checkpoint(&self, src_pos: usize) -> ParseCheckpoint {
        let top = self.layout_stack.last().copied().unwrap_or_default();
        ParseCheckpoint {
            src_pos: src_pos as u32,
            events_len: self.events.len() as u32,
            diags_len: self.diags.len() as u32,
            state_bits: ParseCheckpoint::pack_state(
                self.lex_mode,
                self.layout_stack.len() as u16,
                self.prev_kind,
            ),
            saved_layout_top: top,
        }
    }

    /// Restores the checkpoint and `saved_layout_top`. The scan cache is keyed by all scan
    /// inputs, so its entries remain valid.
    #[inline]
    pub fn rollback(&mut self, cp: ParseCheckpoint) -> usize {
        self.events.truncate(cp.events_len as usize);
        self.diags.truncate(cp.diags_len as usize);
        self.lex_mode = cp.lex_mode();
        self.prev_kind = cp.prev_kind();
        let len = cp.layout_stack_len() as usize;
        self.layout_stack.truncate(len);
        if len > 0 {
            self.layout_stack[len - 1] = cp.saved_layout_top;
        }
        cp.src_pos as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_outer_trial_rewinds_committed_inner_anchors() {
        let mut rt = HostRuntime::new();
        let id = |rt: &mut HostRuntime| {
            rt.next_boundary_id(lignin_base::BoundaryId::ROOT, 1, b"f".to_vec())
        };
        let first = id(&mut rt);
        let outer = rt.begin_branch(1, 0);
        let second = id(&mut rt);
        assert_ne!(first, second);
        let inner = rt.begin_branch(2, 0);
        let third = id(&mut rt);
        assert!(rt.try_commit(inner, 3, 0));
        assert_eq!(rt.rollback_branch(outer, &mut vec![]), Some(1));
        assert!(rt.independent_anchors(|_| true));
        assert_eq!(id(&mut rt), second);
        assert_eq!(id(&mut rt), third);
        let outer = rt.begin_branch(1, 0);
        id(&mut rt);
        assert!(rt.try_commit(outer, 2, 0));
        assert!(rt.pending_anchors.is_empty());
    }

    #[test]
    fn only_a_consuming_error_free_branch_can_commit() {
        let mut rt = HostRuntime::new();
        let mut diagnostics = Vec::new();
        rt.missing_child(&mut diagnostics, 0);
        let checkpoint = BranchCheckpoint::new(&rt, 3, diagnostics.len());
        rt.start_node(7, false, 0);
        assert!(!checkpoint.succeeded(&rt, 3, diagnostics.len()));
        rt.push_token(1, 3, 1, false);
        assert!(checkpoint.succeeded(&rt, 4, diagnostics.len()));
        rt.events[1].extra |= FlatEvent::EXTRA_MISMATCH;
        assert!(!checkpoint.succeeded(&rt, 4, diagnostics.len()));
        rt.missing_child(&mut diagnostics, 4);
        assert_eq!(checkpoint.rollback(&mut rt, &mut diagnostics), 3);
        assert_eq!(rt.events.len(), 1);
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn checkpoint_restores_layout_top_after_misaligned_converge() {
        let mut rt = HostRuntime::new();
        rt.lex_mode = 2;
        rt.prev_kind = 17;
        rt.layout_push(LayoutFrame {
            col_primary: 4,
            col_secondary: 4,
        });
        let cp = rt.checkpoint(12);

        // Simulate misaligned dedent converging stack top in-place inside `try`
        rt.lex_mode = 5;
        rt.prev_kind = 99;
        rt.layout_set_top(LayoutFrame {
            col_primary: 2,
            col_secondary: 2,
        });
        rt.layout_push(LayoutFrame {
            col_primary: 8,
            col_secondary: 8,
        });
        rt.push_token(1, 12, 3, false);

        let pos = rt.rollback(cp);
        assert_eq!(pos, 12);
        assert_eq!(rt.lex_mode, 2);
        assert_eq!(rt.prev_kind, 17);
        assert_eq!(rt.events.len(), 0);
        assert_eq!(rt.layout_stack.len(), 1);
        assert_eq!(
            rt.layout_top(),
            LayoutFrame {
                col_primary: 4,
                col_secondary: 4
            }
        );
    }
}

/// Reads the enclosing declaration's explicit anchor at block entry. Only selected, completed
/// header slots contribute to identity. Comments, whitespace and unselected parameters and return
/// types have no effect.
pub fn boundary_anchor<'a>(
    events: &[FlatEvent],
    source: &[u8],
    slots_for: impl Fn(u16) -> Option<&'a [usize]>,
) -> (u16, Vec<u8>) {
    let mut depth = 0;
    let mut slots = smallvec::SmallVec::<[std::ops::Range<usize>; 12]>::new();
    let mut end = events.len();
    for (i, event) in events.iter().enumerate().rev() {
        match event.tag() {
            EventTag::Finish => {
                if depth == 0 {
                    end = i + 1;
                }
                depth += 1;
            }
            EventTag::Start if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    slots.push(i..end);
                }
            }
            EventTag::Start => {
                let owner = event.kind() as u16;
                let Some(indices) = slots_for(owner) else {
                    continue;
                };
                slots.reverse();
                let mut key = Vec::new();
                for &index in indices {
                    let before = key.len();
                    if indices.len() > 1 {
                        key.extend_from_slice(&0u32.to_le_bytes());
                    }
                    if let Some(range) = slots.get(index) {
                        for token in &events[range.clone()] {
                            if token.tag() != EventTag::Token {
                                continue;
                            }
                            let start = token.payload_a as usize;
                            if let Some(bytes) = source.get(start..start + token.payload_b as usize)
                            {
                                key.extend_from_slice(bytes);
                            }
                        }
                    }
                    if indices.len() > 1 {
                        let len = (key.len() - before - 4) as u32;
                        key[before..before + 4].copy_from_slice(&len.to_le_bytes());
                    }
                }
                if key.is_empty() {
                    key.extend_from_slice(b"__anon__");
                }
                return (owner, key);
            }
            EventTag::Token
            | EventTag::Missing
            | EventTag::Empty
            | EventTag::VirtualAtToken
            | EventTag::VirtualBeforeTrivia
                if depth == 0 =>
            {
                slots.push(i..i + 1)
            }
            _ => {}
        }
    }
    (0, b"__anon__".to_vec())
}
