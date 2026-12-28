pub mod diag;
pub mod id;
pub mod interner;
pub mod parallel;
pub mod text;

pub use diag::{Diagnostic, DiagnosticCode, Severity};
pub use id::{
    BoundaryId, BoundaryInternId, CanonicalAstId, CanonicalPredicateKey, CanonicalUnitKey, DeclId,
    Digest32, EncodedBoundaryState, FileId, LanguageId, LexModeId, LocalNodeIndex, NodeId, RuleId,
    ScopeId, SessionAstId, StructuralDigest128, SymbolId, TypeTermDigest128, TypeTermId, UnitId,
};
pub use interner::{ConcurrentInterner, TypeDigestInterner};
pub use parallel::{DefaultParallelRuntime, ParallelRuntime, par_for_each, par_map, par_map_with};
pub use text::{LineCol, LineIndex, TextRange, TextSize};

pub const LIG_STD_MODULES: &[(&str, &str)] = &[
    ("std/traits", include_str!("std/traits.lig")),
    ("std/layout", include_str!("std/layout.lig")),
];

/// Table-driven cover operations shared by the LIR emitters and the event sink.
pub mod cover {
    pub const TABLE: u16 = 0x8000;
    pub const PARAMETER_GROUP: u32 = 1;
    pub const POSTFIX_LIST: u32 = 2;
    pub const ASSIGNMENT: u32 = 3;
    pub const LHS: u32 = 4;
    pub const HEADER: u32 = 5;
}
