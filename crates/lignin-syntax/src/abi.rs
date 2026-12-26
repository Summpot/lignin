//! 扁平事件缓冲区 ABI 与运行时上下文（规格 03 §5.1）

pub const MAX_PARSE_DEPTH: u32 = 512;
pub const MAX_LEX_STACK_DEPTH: usize = 4096;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EventTag {
    Start = 0,
    Finish = 1,
    Token = 2,
    Virtual = 3,
    Missing = 4,
    Empty = 5,
    Trivia = 6,
    Bogus = 7,
    Tombstone = 8,
    BoundaryEnter = 9,
    BoundaryExit = 10,
}

impl EventTag {
    #[inline]
    pub const fn from_u32(v: u32) -> Self {
        match v & 0xF {
            0 => Self::Start,
            1 => Self::Finish,
            2 => Self::Token,
            3 => Self::Virtual,
            4 => Self::Missing,
            5 => Self::Empty,
            6 => Self::Trivia,
            7 => Self::Bogus,
            8 => Self::Tombstone,
            9 => Self::BoundaryEnter,
            _ => Self::BoundaryExit,
        }
    }
}

/// 16 字节定宽扁平事件
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlatEvent {
    /// 高 4 位 EventTag，低 28 位 Kind/Flags
    pub tag_and_kind: u32,
    /// Token 偏移 / forward_parent 相对跳转 / 槽位下标 / 边界 RuleId
    pub payload_a: u32,
    /// Token 长度 / DEDENT threshold_col_8 / TriviaKind+flags
    pub payload_b: u32,
    /// TriviaFlags / ctx_hazard 标志 / Anchor 类型
    pub extra: u32,
}

const _: () = assert!(core::mem::size_of::<FlatEvent>() == 16);

impl FlatEvent {
    pub const KIND_MASK: u32 = 0x0FFF_FFFF;
    pub const EXTRA_ANCHOR_BEFORE_TRIVIA: u32 = 1 << 0;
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
    pub const fn is_anchor_before_trivia(self) -> bool {
        (self.extra & Self::EXTRA_ANCHOR_BEFORE_TRIVIA) != 0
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

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct StackMeta {
    pub len: u32,
    pub cap: u32,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrapCode {
    None = 0,
    DepthExceeded = 1,
    StackOverflow = 2,
    FuelExhausted = 3,
}

/// 跨目标扁平运行时上下文（供 Cranelift/Wasm ABI 对接）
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
    pub state_slots_ptr: *mut u64,
    pub stacks_meta_ptr: *mut StackMeta,
    pub call_depth: u32,
    pub fuel_rem: u64,
    pub trap_code: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    pub src_pos: usize,
    pub events_len: usize,
    pub diags_len: usize,
}

/// 跨目标扁平边界元数据（保留完整 64 位 BoundaryId，供 TreeSink 双视图构建使用）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoundaryEventMeta {
    pub boundary_id: lignin_base::BoundaryId,
    pub rule_id: lignin_base::RuleId,
    pub is_erased: bool,
    pub has_self_attr_write: bool,
}

/// Cover Grammar 有界事件原地重塑（规格 03 §5.1）
/// 将 `events[start]` 的起始节点 `kind` 原地重分类为 `op_id`（低 16 位目标 kind）
#[inline]
pub fn reshape_events_slice(events: &mut [FlatEvent], start: usize, op_id: u16) {
    if let Some(ev) = events.get_mut(start)
        && ev.tag() == EventTag::Start
    {
        let tag_bits = ev.tag_and_kind & !FlatEvent::KIND_MASK;
        ev.tag_and_kind = tag_bits | (op_id as u32 & FlatEvent::KIND_MASK);
    }
}

/// Safe Rust 宿主运行时，持有扁平事件/诊断/状态栈/恢复集/边界元数据/Fuel 缓冲
#[derive(Debug, Default)]
pub struct HostRuntime {
    pub events: Vec<FlatEvent>,
    pub diags: Vec<FlatDiag>,
    pub state_slots: Vec<u64>,
    pub stacks: Vec<Vec<u64>>,
    pub recovery_stack: Vec<Vec<u16>>,
    pub boundary_metas: Vec<BoundaryEventMeta>,
    pub call_depth: u32,
    pub fuel_rem: u64,
    pub trap: Option<TrapCode>,
}

impl HostRuntime {
    pub fn new(state_slot_count: usize, stack_count: usize) -> Self {
        Self {
            events: Vec::with_capacity(256),
            diags: Vec::new(),
            state_slots: vec![0; state_slot_count],
            stacks: vec![Vec::new(); stack_count],
            recovery_stack: Vec::new(),
            boundary_metas: Vec::new(),
            call_depth: 0,
            fuel_rem: u64::MAX,
            trap: None,
        }
    }

    pub fn with_fuel(mut self, fuel: u64) -> Self {
        self.fuel_rem = fuel;
        self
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
    pub fn enter_boundary(
        &mut self,
        boundary_id: lignin_base::BoundaryId,
        rule_id: lignin_base::RuleId,
        is_erased: bool,
        has_self_attr_write: bool,
    ) -> u32 {
        let meta_idx = self.boundary_metas.len() as u32;
        self.boundary_metas.push(BoundaryEventMeta {
            boundary_id,
            rule_id,
            is_erased,
            has_self_attr_write,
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
    pub fn exit_boundary(&mut self, meta_idx: u32) {
        self.events
            .push(FlatEvent::new(EventTag::BoundaryExit, 0, meta_idx, 0, 0));
    }

    #[inline]
    pub fn reshape_events(&mut self, start_marker: usize, op_id: u16) {
        reshape_events_slice(&mut self.events, start_marker, op_id);
    }

    #[inline]
    pub fn recovery_push(&mut self, kind: u16) {
        if let Some(top) = self.recovery_stack.last_mut() {
            top.push(kind);
        } else {
            self.recovery_stack.push(vec![kind]);
        }
    }

    #[inline]
    pub fn recovery_push_frame(&mut self, kinds: Vec<u16>) {
        self.recovery_stack.push(kinds);
    }

    #[inline]
    pub fn recovery_pop(&mut self) {
        self.recovery_stack.pop();
    }

    #[inline]
    pub fn recovery_contains(&self, kind: u16) -> bool {
        self.recovery_stack
            .iter()
            .rev()
            .any(|frame| frame.contains(&kind))
    }

    #[inline]
    pub fn enter_call(&mut self) -> bool {
        if self.call_depth >= MAX_PARSE_DEPTH {
            self.trap = Some(TrapCode::DepthExceeded);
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
    pub fn start_node(&mut self, kind: u16, is_list: bool, ctx_hazard: u8) -> usize {
        let extra = (if is_list { FlatEvent::EXTRA_IS_LIST } else { 0 })
            | ((ctx_hazard as u32) << FlatEvent::EXTRA_CTX_HAZARD_SHIFT);
        let idx = self.events.len();
        self.events.push(FlatEvent::new(EventTag::Start, kind as u32, 0, 0, extra));
        idx
    }

    #[inline]
    pub fn finish_node(&mut self) {
        self.events.push(FlatEvent::new(EventTag::Finish, 0, 0, 0, 0));
    }

    /// Pratt 左递归包裹：在 `marker` 前建立父节点（通过 forward_parent 相对偏移链接）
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
        self.events
            .push(FlatEvent::new(EventTag::Token, kind as u32, offset, len, extra));
    }

    #[inline]
    pub fn push_virtual_token(&mut self, kind: u16, before_trivia: bool, threshold_col_8: u32) {
        let extra = if before_trivia {
            FlatEvent::EXTRA_ANCHOR_BEFORE_TRIVIA
        } else {
            0
        };
        self.events.push(FlatEvent::new(
            EventTag::Virtual,
            kind as u32,
            0,
            threshold_col_8,
            extra,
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

    #[inline]
    pub fn checkpoint(&self, src_pos: usize) -> Checkpoint {
        Checkpoint {
            src_pos,
            events_len: self.events.len(),
            diags_len: self.diags.len(),
        }
    }

    #[inline]
    pub fn rollback(&mut self, cp: Checkpoint) -> usize {
        self.events.truncate(cp.events_len);
        self.diags.truncate(cp.diags_len);
        cp.src_pos
    }

    #[inline]
    pub fn stack_push(&mut self, stack_id: usize, val: u64) -> bool {
        let s = &mut self.stacks[stack_id];
        if s.len() >= MAX_LEX_STACK_DEPTH {
            self.trap = Some(TrapCode::StackOverflow);
            return false;
        }
        s.push(val);
        true
    }

    #[inline]
    pub fn stack_pop(&mut self, stack_id: usize) -> u64 {
        self.stacks[stack_id].pop().unwrap_or(0)
    }

    #[inline]
    pub fn stack_top(&self, stack_id: usize) -> u64 {
        self.stacks[stack_id].last().copied().unwrap_or(0)
    }

    #[inline]
    pub fn stack_second(&self, stack_id: usize) -> u64 {
        let s = &self.stacks[stack_id];
        if s.len() >= 2 { s[s.len() - 2] } else { 0 }
    }

    #[inline]
    pub fn stack_set_top(&mut self, stack_id: usize, val: u64) {
        if let Some(last) = self.stacks[stack_id].last_mut() {
            *last = val;
        }
    }

    #[inline]
    pub fn stack_len(&self, stack_id: usize) -> usize {
        self.stacks[stack_id].len()
    }
}
