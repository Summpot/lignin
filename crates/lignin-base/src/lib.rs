mod categories;
pub mod diag;
pub mod id;
pub mod interner;
pub mod language;
pub mod parallel;
pub mod peg;
pub mod text;

pub use diag::{Diagnostic, DiagnosticCode, Severity};
pub use id::{
    BoundaryId, BoundaryInternId, CanonicalAstId, CanonicalPredicateKey, CanonicalUnitKey, DeclId,
    Digest32, FileId, LexModeId, LocalNodeIndex, NodeId, RuleId, ScopeId, SessionAstId,
    StructuralDigest128, SymbolId, TypeTermDigest128, TypeTermId, UnitId,
};
pub use interner::{ConcurrentInterner, TypeDigestInterner};
pub use language::{LanguageId, LanguageKey, LanguageRegistry};
pub use parallel::{DefaultParallelRuntime, ParallelRuntime, par_for_each, par_map, par_map_with};
pub use text::{LineCol, LineIndex, TextRange, TextSize};

/// Resolved node kinds and slots used while collecting facts for an erased body.
/// AOT parsers borrow string literals. JIT and Wasm parser tables own their strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoundaryRule<S> {
    MemberWrite {
        kind: u16,
        slot: u16,
        receiver: S,
        separator: char,
    },
    LocalImport {
        kind: u16,
        slot: u16,
        relative: Option<char>,
    },
}

impl<S> BoundaryRule<S> {
    pub fn map_receiver<T>(&self, convert: impl FnOnce(&S) -> T) -> BoundaryRule<T> {
        match self {
            Self::MemberWrite {
                kind,
                slot,
                receiver,
                separator,
            } => BoundaryRule::MemberWrite {
                kind: *kind,
                slot: *slot,
                receiver: convert(receiver),
                separator: *separator,
            },
            Self::LocalImport {
                kind,
                slot,
                relative,
            } => BoundaryRule::LocalImport {
                kind: *kind,
                slot: *slot,
                relative: *relative,
            },
        }
    }
}

/// Table-driven cover operations shared by the LIR emitters and the event sink.
pub mod cover {
    pub const TABLE: u16 = 0x8000;
    pub const GROUP_LIST: u32 = 1;
    pub const RETAG_PARENT_ON_SEPARATOR: u32 = 2;
    pub const ASSIGNMENT: u32 = 3;
    pub const LHS: u32 = 4;
    pub const SEPARATED_FIELDS: u32 = 5;
    pub const MATCHING: u32 = 6;
    pub const RETAG: u32 = 7;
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

/// Kind zero is EOF. Token kinds index the recovery bitmap and node kinds follow them.
pub const FIRST_RULE_KIND: u16 = 512;
/// Unknown token, bogus node and missing node occupy the last three 12-bit values.
pub const FIRST_RESERVED_KIND: u16 = 0x0ffd;
pub const CHECKPOINT_FIELD_LIMIT: usize = 1 << 10;
