//! Compiled grammar with expanded templates, token lookup tables, a stateless DFA per lexer mode,
//! FIRST and FOLLOW sets, the AST schema and semantic fact tables.

use std::collections::{BTreeMap, BTreeSet};

use crate::surface::{LayoutMetricKind, LayoutRuleKind, MisalignKind, PeekPat};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledGrammarIr {
    pub language_name: String,
    pub grammar_hash_hex: String,
    pub tokens: Vec<CompiledToken>,
    pub virtual_tokens: Vec<(String, u16)>,
    pub token_kind_by_name: BTreeMap<String, u16>,
    /// One DFA per mode, indexed by mode ID. Mode zero is the initial lexer.
    pub modes: Vec<CompiledMode>,
    pub mode_id_by_name: BTreeMap<String, u16>,
    pub asi: Option<CompiledAsi>,
    pub recovery_delimiters: Vec<(u16, u16)>,
    pub predicates: CompiledPredicates,
    pub rules: Vec<CompiledRule>,
    pub node_schemas: Vec<CompiledNodeSchema>,
    pub root_rule: Option<String>,
    /// Restartable list kind to number of direct slots per iteration.
    pub reparse_lists: BTreeMap<u16, u8>,
    pub rewrite_entries: Vec<u16>,
    pub highlights: CompiledHighlights,
    pub sem_tables: CompiledSemTables,
    pub nullable_rules: BTreeSet<String>,
    pub first_sets: BTreeMap<String, BTreeSet<u16>>,
    pub follow_sets: BTreeMap<String, BTreeSet<u16>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledHighlights {
    pub tokens: Vec<Option<crate::HighlightKind>>,
    pub rules: Vec<crate::HighlightRule<Vec<crate::HighlightStep>>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledPredicates {
    pub ops: Vec<lignin_base::peg::Op>,
    pub entries: BTreeMap<String, (u32, Option<crate::ParamType>)>,
    /// Prefix of the LIR string table used by exact token-text comparisons.
    pub strings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledAsi {
    pub token_kind: u16,
    pub triggers: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "runtime-tables",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub struct CompiledDelimited {
    pub open_prefix: String,
    pub close_quote: String,
    pub count_char: u8,
    pub min_count: usize,
    pub nested: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledToken {
    pub kind: u16,
    pub name: String,
    pub is_trivia: bool,
    pub is_virtual: bool,
    pub trivia_kind: u8,
    pub has_newline: bool,
    pub newline_if_contains: Option<String>,
    pub static_text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledMode {
    pub id: u16,
    pub name: String,
    pub extends: Option<String>,
    pub dfa: CompiledDfa,
    pub token_kinds: Vec<u16>,
    pub delimited: Vec<(u16, CompiledDelimited)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "runtime-tables",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub struct CompiledDfa {
    /// Each state has 128 ASCII transitions. `u16::MAX` means no transition.
    pub states: Vec<[u16; 128]>,
    /// Default transition for non-ASCII input at each state.
    pub non_ascii_next: Vec<u16>,
    /// Transitions for non-ASCII `XID_Start` characters.
    pub xid_start_next: Vec<u16>,
    /// Transitions for `XID_Continue` characters outside `XID_Start`.
    pub xid_continue_next: Vec<u16>,
    /// Only edges that differ from the scalar's Unicode class. A long literal
    /// needs one exception per scalar, independent of the number of states.
    pub unicode_next: BTreeMap<(u16, char), u16>,
    /// Only states that test general categories need the full product with XID.
    pub category_next: BTreeMap<u16, [u16; 15]>,
    /// Token kind accepted by each state, or `u16::MAX` for a nonaccepting state.
    pub accept: Vec<u16>,
}

impl CompiledDfa {
    pub fn next_unicode(&self, state: usize, ch: char) -> u16 {
        use lignin_base::text::UnicodeClass;
        if let Some(&next) = self.unicode_next.get(&(state as u16, ch)) {
            return next;
        }
        if let Some(row) = self.category_next.get(&(state as u16)) {
            return row[lignin_base::text::unicode_partition(ch)];
        }
        let other = self.non_ascii_next[state];
        if self.xid_start_next[state] == other && self.xid_continue_next[state] == other {
            return other;
        }
        match UnicodeClass::of(ch) {
            UnicodeClass::XidStart => self.xid_start_next[state],
            UnicodeClass::XidContinue => self.xid_continue_next[state],
            UnicodeClass::Other => other,
        }
    }

    /// The inline trivia scans implement exactly `[ \t]+` and a single LF.
    /// A matching trivia category alone does not guarantee the same token span.
    pub fn can_inline_trivia(&self, kind: u16, trivia_kind: u8) -> bool {
        let Some(start) = self.states.first() else {
            return false;
        };
        let next = match trivia_kind {
            0 if start[b' ' as usize] == start[b'\t' as usize] => start[b' ' as usize],
            1 => start[b'\n' as usize],
            _ => return false,
        };
        let state = next as usize;
        self.accept.get(state) == Some(&kind)
            && self.all_unicode_go_to(state, u16::MAX)
            && self.states[state].iter().enumerate().all(|(byte, &edge)| {
                let loop_back = trivia_kind == 0 && matches!(byte as u8, b' ' | b'\t');
                edge == if loop_back { next } else { u16::MAX }
            })
    }

    /// Class edges followed by exact scalar overrides for this state.
    pub fn unicode_edges(&self, state: usize) -> impl Iterator<Item = (Option<char>, u16)> + '_ {
        [
            (None, self.non_ascii_next[state]),
            (None, self.xid_start_next[state]),
            (None, self.xid_continue_next[state]),
        ]
        .into_iter()
        .chain(
            self.category_next
                .get(&(state as u16))
                .into_iter()
                .flatten()
                .map(|&edge| (None, edge)),
        )
        .chain(
            self.unicode_next
                .range((state as u16, char::MIN)..=(state as u16, char::MAX))
                .map(|(&(_, ch), &edge)| (Some(ch), edge)),
        )
    }

    pub fn all_unicode_go_to(&self, state: usize, next: u16) -> bool {
        self.unicode_edges(state).all(|(_, edge)| edge == next)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompiledRuleKind {
    Node,
    Choice,
    Pratt,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledCtxParam {
    pub name: String,
    pub bit: u8,
    pub default: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledValidateLhs {
    pub field_slot: usize,
    pub allowed_kinds: Vec<u16>,
    pub nested_kinds: Vec<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrattFixity {
    Prefix,
    Postfix,
    InfixLeft,
    InfixRight,
    InfixNone,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledPrattPrec {
    /// The parser rejects this operator when the context bit is set. Rewrites
    /// use the same bit to decide whether to parenthesize its subtree.
    pub unless_bit: Option<u8>,
    pub when: Option<String>,
    pub fixity: PrattFixity,
    pub bp: u32,
    pub op_name: String,
    pub op_kind: u16,
    pub tokens: Vec<u16>,
    pub postfix_rule: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledLayoutBlock {
    pub metric: LayoutMetricKind,
    pub rule: LayoutRuleKind,
    pub close_on: Vec<u16>,
    pub open_kind: u16,
    pub close_kind: u16,
    pub on_misalign: MisalignKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledRetry {
    pub start_predicate: String,
    pub after_item: usize,
    pub end_predicate: String,
    pub target: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledRule {
    pub param: Option<crate::RuleParam>,
    pub cut_after: Option<usize>,
    pub symbol_scope: bool,
    pub name: String,
    pub binding_power: Option<u32>,
    pub kind: CompiledRuleKind,
    pub syntax_kind: u16,
    pub is_list: bool,
    pub recover_until: Vec<u16>,
    pub recover_consume: bool,
    pub boundary_target: Option<(bool, String)>,
    pub boundary_anchor: Vec<String>,
    pub layout_block: Option<CompiledLayoutBlock>,
    pub contributes_interface: bool,
    pub ctx_params: Vec<CompiledCtxParam>,
    pub validate_lhs: Option<CompiledValidateLhs>,
    pub cover_tables: Vec<Vec<u32>>,
    pub retry: Option<CompiledRetry>,
    pub is_ctx_reset: bool,
    pub ctx_hazard_mask: u8,
    pub body: CompiledRuleBody,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompiledRuleBody {
    Sequence(Vec<CompiledSeqItem>),
    Choice(Vec<CompiledBranch>),
    Pratt {
        line_continuation: Option<u8>,
        atoms: Vec<CompiledBranch>,
        precs: Vec<CompiledPrattPrec>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompiledSeqItem {
    Bind {
        kind: u16,
        class: u32,
    },
    Token {
        kind: u16,
        required: bool,
    },
    TokText {
        kind: u16,
        text: String,
    },
    Rule {
        name: String,
        syntax_kind: u16,
        required: bool,
    },
    CallWithCtx {
        argument: Option<lignin_base::peg::Arg>,
        name: String,
        syntax_kind: u16,
        ctx_overrides: Vec<(u8, bool)>,
        min_bp: Option<u32>,
        required: bool,
    },
    Optional(Box<CompiledSeqItem>),
    /// An inline `(? (seq ...))` occupies one optional child slot so later fields keep their slot
    /// indices whether the group is present or absent.
    OptionalGroup {
        group_kind: u16,
        items: Vec<CompiledSeqItem>,
    },
    RepeatZero {
        item: Box<CompiledSeqItem>,
        list_kind: u16,
    },
    RepeatOne {
        item: Box<CompiledSeqItem>,
        list_kind: u16,
    },
    Seq(Vec<CompiledSeqItem>),
    Alt(Vec<CompiledSeqItem>),
    Field {
        name: String,
        item: Box<CompiledSeqItem>,
    },
    Guard {
        pred: String,
        item: Box<CompiledSeqItem>,
    },
    WithLexMode {
        mode_id: u16,
        items: Vec<CompiledSeqItem>,
    },
    Virtual {
        kind: u16,
        anchor_before_trivia: bool,
        when: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledBranch {
    pub argument: Option<lignin_base::peg::Arg>,
    pub peek: Vec<PeekPat>,
    pub ctx_cond: Option<String>,
    pub target_rule: String,
    pub target_kind: u16,
    pub first_tokens: BTreeSet<u16>,
    pub is_try: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldCardinality {
    Required,
    Optional,
    List,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledNodeField {
    pub name: String,
    pub rust_name: String,
    pub slot_index: usize,
    /// Slot within the enclosing `OptionalGroup`, if any.
    pub sub_slot_index: Option<usize>,
    pub type_name: String,
    pub is_token: bool,
    pub cardinality: FieldCardinality,
    /// Minimum binding power required to insert an expression here without parentheses.
    pub min_bp: u32,
    /// Context flags that require parentheses if the inserted subtree has a matching hazard.
    pub ctx_mask: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledNodeSchema {
    pub name: String,
    pub syntax_kind: u16,
    pub is_choice: bool,
    pub fields: Vec<CompiledNodeField>,
    pub variants: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompiledScopeAction {
    OpenScope {
        tag: String,
    },
    Declare {
        name_slot: u16,
        namespace: String,
        entity_kind: String,
        visibility: String,
    },
    Reference {
        name_slot: u16,
        namespace: String,
    },
    Import {
        path_slot: u16,
        is_star: bool,
    },
    Export {
        name_slot: u16,
    },
    MemberAccess {
        recv_slot: u16,
        member_slot: u16,
    },
    NameJump {
        global: bool,
    },
    NarrowingGuard {
        cond_slot: u16,
        body_slot: u16,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledScopeRule {
    pub name: String,
    pub node_kind: u16,
    pub action: CompiledScopeAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompiledTypingAction {
    Literal { builtin: String },
    Annotation { type_slot: u16 },
    CallReturn { callee_slot: u16 },
    MemberType { recv_slot: u16, member_slot: u16 },
    AssignFlow { lhs_slot: u16, rhs_slot: u16 },
    SelfAttrWrite { attr_slot: u16, rhs_slot: u16 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledTypingRule {
    pub name: String,
    pub node_kind: u16,
    pub action: CompiledTypingAction,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct CompiledSemTables {
    pub boundary_rules: Vec<lignin_base::BoundaryRule<String>>,
    pub trait_impls: Vec<CompiledTraitImpl>,
    pub scope_rules: Vec<CompiledScopeRule>,
    pub typing_rules: Vec<CompiledTypingRule>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledTraitImpl {
    pub trait_name: String,
    pub node_name: String,
    pub node_kind: u16,
    pub methods: Vec<(String, String)>,
}

/// Parser metadata needed to re-insert a fragment in its destination context.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "runtime-tables",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub struct CompiledRewrite {
    pub slots: Vec<(u16, usize, u32, u8)>,
    pub operators: Vec<(u16, u32)>,
    pub expressions: Vec<u16>,
    pub entries: Vec<u16>,
    pub layout: bool,
}

impl CompiledGrammarIr {
    pub fn pratt_triggers(&self, op: &CompiledPrattPrec) -> Vec<u16> {
        match &op.postfix_rule {
            Some(rule) => self
                .first_sets
                .get(rule)
                .into_iter()
                .flatten()
                .copied()
                .collect(),
            None => op.tokens.clone(),
        }
    }

    pub fn context_rules(&self) -> Vec<(u16, u8, bool)> {
        let mut entries = Vec::new();
        for r in &self.rules {
            if r.is_ctx_reset {
                entries.push((r.syntax_kind, 0, true));
            }
            if let CompiledRuleBody::Pratt { precs, .. } = &r.body {
                for pr in precs {
                    if let Some(bit) = pr.unless_bit {
                        entries.push((pr.op_kind, 1u8 << bit, false));
                    }
                }
            }
        }
        entries.sort_unstable();
        entries
    }

    pub fn rewrite_syntax(&self) -> CompiledRewrite {
        let mut info = CompiledRewrite {
            entries: self.rewrite_entries.clone(),
            ..Default::default()
        };
        for schema in &self.node_schemas {
            for field in &schema.fields {
                if field.min_bp != 0 || field.ctx_mask != 0 {
                    info.slots.push((
                        schema.syntax_kind,
                        field.slot_index,
                        field.min_bp,
                        field.ctx_mask,
                    ));
                }
            }
        }
        for rule in &self.rules {
            info.layout |= rule.layout_block.is_some();
            if let Some(bp) = rule.binding_power {
                info.operators.push((rule.syntax_kind, bp));
            }
            if let CompiledRuleBody::Pratt { precs, .. } = &rule.body {
                if rule.param.is_none() {
                    info.expressions.push(rule.syntax_kind);
                }
                info.operators
                    .extend(precs.iter().map(|op| (op.op_kind, op.bp)));
            }
        }
        info
    }

    /// Maps each declaration kind to its composite anchor slots. Multiple declarations can share
    /// the same block rule.
    pub fn boundary_anchor_slots(&self) -> BTreeMap<u16, Vec<usize>> {
        self.rules
            .iter()
            .filter(|r| r.boundary_target.is_some())
            .map(|r| {
                let schema = self
                    .node_schemas
                    .iter()
                    .find(|schema| schema.syntax_kind == r.syntax_kind);
                let slots = r
                    .boundary_anchor
                    .iter()
                    .filter_map(|name| {
                        schema?
                            .fields
                            .iter()
                            .find(|field| field.name == *name)
                            .map(|field| field.slot_index)
                    })
                    .collect();
                (r.syntax_kind, slots)
            })
            .collect()
    }
}
